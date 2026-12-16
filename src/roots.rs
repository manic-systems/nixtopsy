use std::{
   collections::{
      BTreeSet,
      HashMap,
      HashSet,
   },
   env,
   fs,
   hash::BuildHasher,
   io::{
      self,
      BufRead as _,
   },
   path::{
      Path,
      PathBuf,
   },
   process::Command,
};

use crate::store::{
   NixStore,
   StoreError,
   run_streaming,
};

const PRINT_ROOTS: &str = "nix-store --gc --print-roots";
const HASH_ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
const HASH_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Holder {
   Link(PathBuf),
   Process {
      command: Option<String>,
      pid:     u32,
   },
   /// Censored root from the daemon, such as `{censored}`.
   Censored(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Root {
   pub holder: Holder,
   /// Store path basename (`<hash>-<name>`).
   pub target: String,
}

#[derive(Debug, Default)]
pub struct Scan {
   pub roots:            Vec<Root>,
   /// Other users' processes with unreadable `/proc` entries.
   pub hidden_processes: usize,
   /// Indirect links in directories this user cannot read.
   pub hidden_links:     usize,
   pub unreadable:       Vec<(PathBuf, io::Error)>,
}

/// Scan gcroots, profiles, and `/proc` directly without the daemon.
#[must_use = "returns the discovered GC roots"]
pub fn scan(store: &NixStore) -> Scan {
   let mut found = Scan::default();
   let state_dir =
      env::var_os("NIX_STATE_DIR").map_or_else(|| PathBuf::from("/nix/var/nix"), PathBuf::from);
   for dir in ["gcroots", "profiles"] {
      walk_links(&state_dir.join(dir), store, &mut found);
   }
   scan_processes(store, &mut found);
   found.roots.sort_unstable();
   found.roots.dedup();
   found
}

/// Walk symlinks one indirection deep, matching Nix's `findRoots`.
fn walk_links(dir: &Path, store: &NixStore, found: &mut Scan) {
   let entries = match fs::read_dir(dir) {
      Ok(entries) => entries,
      Err(e) if e.kind() == io::ErrorKind::NotFound => return,
      Err(e) => {
         found.unreadable.push((dir.to_path_buf(), e));
         return;
      },
   };

   for item in entries {
      let entry = match item {
         Ok(entry) => entry,
         Err(e) => {
            found.unreadable.push((dir.to_path_buf(), e));
            continue;
         },
      };
      let link = entry.path();
      let Ok(kind) = entry.file_type() else {
         continue;
      };

      if kind.is_dir() {
         walk_links(&link, store, found);
         continue;
      }
      if !kind.is_symlink() {
         continue;
      }

      let Ok(target) = fs::read_link(&link) else {
         continue;
      };
      if let Some(name) = store_name(store, target.as_os_str().as_encoded_bytes()) {
         found.roots.push(Root {
            holder: Holder::Link(link),
            target: name,
         });
      } else {
         let outside = dir.join(target);
         match fs::read_link(&outside) {
            Ok(next) => {
               if let Some(name) = store_name(store, next.as_os_str().as_encoded_bytes()) {
                  found.roots.push(Root {
                     holder: Holder::Link(outside),
                     target: name,
                  });
               }
            },
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => found.hidden_links += 1,
            Err(_) => {},
         }
      }
   }
}

/// Scan readable `/proc` entries for store path references.
fn scan_processes(store: &NixStore, found: &mut Scan) {
   let proc_dir = Path::new("/proc");
   let entries = match fs::read_dir(proc_dir) {
      Ok(entries) => entries,
      Err(e) if e.kind() == io::ErrorKind::NotFound => return,
      Err(e) => {
         found.unreadable.push((proc_dir.to_path_buf(), e));
         return;
      },
   };

   for entry in entries.filter_map(Result::ok) {
      let Some(pid) = entry
         .file_name()
         .to_str()
         .and_then(|n| n.parse::<u32>().ok())
      else {
         continue;
      };
      let dir = entry.path();

      let maps = match fs::read(dir.join("maps")) {
         Ok(maps) => maps,
         Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            found.hidden_processes += 1;
            continue;
         },
         Err(_) => continue,
      };

      let mut names = BTreeSet::new();
      store_names_in(store, &maps, &mut names);
      if let Ok(environ) = fs::read(dir.join("environ")) {
         store_names_in(store, &environ, &mut names);
      }

      let fds = fs::read_dir(dir.join("fd"))
         .into_iter()
         .flatten()
         .filter_map(|fd| Some(fd.ok()?.path()));
      for link in [dir.join("exe"), dir.join("cwd")].into_iter().chain(fds) {
         if let Ok(target) = fs::read_link(link) {
            store_names_in(store, target.as_os_str().as_encoded_bytes(), &mut names);
         }
      }

      if names.is_empty() {
         continue;
      }
      let command = command_of(pid);
      found.roots.extend(names.into_iter().map(|name| {
         Root {
            holder: Holder::Process {
               command: command.clone(),
               pid,
            },
            target: name,
         }
      }));
   }
}

/// Query `nix-store --gc --print-roots` for roots targeting `wanted`.
pub fn ask_daemon<H>(store: &NixStore, wanted: &HashSet<String, H>) -> Result<Vec<Root>, StoreError>
where
   H: BuildHasher,
{
   let mut cmd = Command::new("nix-store");
   cmd.args(["--gc", "--print-roots"]);
   let mut roots = run_streaming(PRINT_ROOTS, &mut cmd, |stdout| {
      let mut found = Vec::new();
      let mut commands = HashMap::<u32, Option<String>>::new();
      for item in stdout.lines() {
         let line = item.map_err(|cause| {
            StoreError::Read {
               command: PRINT_ROOTS,
               cause,
            }
         })?;
         let Some((raw, target)) = parse_root_line(&line) else {
            return Err(StoreError::Line {
               command: PRINT_ROOTS,
               line,
            });
         };
         let Some(name) = store_name(store, target.as_bytes()).filter(|n| wanted.contains(n))
         else {
            continue;
         };

         let pid = raw
            .strip_prefix("/proc/")
            .and_then(|rest| rest.split('/').next())
            .or_else(|| raw.strip_prefix("{temp:")?.strip_suffix('}'))
            .and_then(|n| n.parse::<u32>().ok());
         let holder = match pid {
            Some(number) => {
               Holder::Process {
                  command: commands
                     .entry(number)
                     .or_insert_with(|| command_of(number))
                     .clone(),
                  pid:     number,
               }
            },
            None if raw.starts_with('{') => Holder::Censored(raw),
            None => Holder::Link(PathBuf::from(raw)),
         };
         found.push(Root {
            holder,
            target: name,
         });
      }
      Ok(found)
   })?;
   roots.sort_unstable();
   roots.dedup();
   Ok(roots)
}

/// Parse `"<root>" -> <store path>` and unquote `<root>`.
fn parse_root_line(line: &str) -> Option<(String, &str)> {
   let (quoted, target) = line.rsplit_once(" -> ")?;
   let Some(inner) = quoted.strip_prefix('"').and_then(|q| q.strip_suffix('"')) else {
      return Some((quoted.to_string(), target));
   };
   let mut holder = String::with_capacity(inner.len());
   let mut chars = inner.chars();
   while let Some(c) = chars.next() {
      holder.push(if c == '\\' { chars.next()? } else { c });
   }
   Some((holder, target))
}

fn command_of(pid: u32) -> Option<String> {
   let comm = fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
   Some(comm.trim_end().to_string())
}

/// Extract `<hash>-<name>` if `path` is inside `store`.
fn store_name(store: &NixStore, path: &[u8]) -> Option<String> {
   let rest = path.strip_prefix(store.as_str().as_bytes())?;
   let name = take_name(rest);
   (name.len() == rest.len() || rest.get(name.len()) == Some(&b'/'))
      .then(|| valid_name(name))
      .flatten()
}

/// Find all `<hash>-<name>` store references in `bytes`.
fn store_names_in(store: &NixStore, bytes: &[u8], names: &mut BTreeSet<String>) {
   let prefix = store.as_str().as_bytes();
   let mut rest = bytes;
   while let Some(at) = rest.windows(prefix.len()).position(|w| w == prefix) {
      let tail = &rest[at + prefix.len()..];
      let name = take_name(tail);
      if let Some(valid) = valid_name(name) {
         names.insert(valid);
      }
      rest = &tail[name.len()..];
   }
}

fn take_name(bytes: &[u8]) -> &[u8] {
   let len = bytes
      .iter()
      .position(|&b| !(b.is_ascii_alphanumeric() || b"+-._?=".contains(&b)))
      .unwrap_or(bytes.len());
   &bytes[..len]
}

fn valid_name(name: &[u8]) -> Option<String> {
   let (hash, rest) = name.split_at_checked(HASH_LEN)?;
   let named = rest.len() > 1 && rest.first() == Some(&b'-');
   let hashed = hash.iter().all(|b| HASH_ALPHABET.contains(b));
   (named && hashed)
      .then(|| str::from_utf8(name).ok().map(str::to_string))
      .flatten()
}
