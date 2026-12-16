use std::{
   collections::{
      BTreeSet,
      HashMap,
   },
   fmt,
   io::{
      self,
      BufReader,
      Read as _,
   },
   ops::{
      Index,
      IndexMut,
   },
   process::{
      ChildStdout,
      Command,
      ExitStatus,
      Stdio,
   },
   thread,
};

use flub::Error;
use serde::{
   Deserialize,
   Deserializer,
   de::{
      DeserializeSeed,
      Error as _,
      IgnoredAny,
      MapAccess,
      Visitor,
   },
};

/// A representation of a compact index into [`StoreEnv::paths`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(usize);

impl<T> Index<NodeId> for [T] {
   type Output = T;

   fn index(&self, index: NodeId) -> &T {
      &self[index.0]
   }
}

impl<T> IndexMut<NodeId> for [T] {
   fn index_mut(&mut self, index: NodeId) -> &mut T {
      &mut self[index.0]
   }
}

impl<T> Index<NodeId> for Vec<T> {
   type Output = T;

   fn index(&self, index: NodeId) -> &T {
      &self[index.0]
   }
}

impl<T> IndexMut<NodeId> for Vec<T> {
   fn index_mut(&mut self, index: NodeId) -> &mut T {
      &mut self[index.0]
   }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum NixStore {
   Default,
   Custom(String),
}

impl NixStore {
   #[must_use = "returns the normalized NixStore"]
   pub fn from_path(p: &str) -> Self {
      let mut path = p.to_string();
      if !path.ends_with('/') {
         path.push('/');
      }
      if path == "/nix/store/" {
         Self::Default
      } else {
         Self::Custom(path)
      }
   }

   #[must_use = "returns the store directory prefix"]
   pub const fn as_str(&self) -> &str {
      match self {
         Self::Default => "/nix/store/",
         Self::Custom(s) => s.as_str(),
      }
   }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct StoreName {
   pub name: String,
}

impl StoreName {
   #[must_use = "returns the parsed StoreName if path is in store"]
   pub fn from_path(store: &NixStore, path: &str) -> Option<Self> {
      let prefix = store.as_str();
      if !path.starts_with(prefix) {
         return None;
      }
      let rest = &path[prefix.len()..];
      let first = rest.split('/').next().filter(|s| !s.is_empty())?;
      Some(Self {
         name: first.to_string(),
      })
   }

   #[must_use = "returns the full store path string"]
   pub fn to_path(&self, store: &NixStore) -> String {
      let mut s = store.as_str().to_string();
      s.push_str(&self.name);
      s
   }

   /// Returns (hash-with-trailing-dash, rest).
   #[must_use = "returns the hash prefix and short name"]
   pub fn split_short(&self) -> (&str, &str) {
      self.name.find('-').map_or((self.name.as_str(), ""), |idx| {
         (&self.name[..=idx], &self.name[idx + 1..])
      })
   }

   #[must_use = "returns the short package name"]
   pub fn short(&self) -> &str {
      let (_, s) = self.split_short();
      if s.is_empty() { self.name.as_str() } else { s }
   }

   #[must_use = "returns the disambiguated short name"]
   pub fn short_with_disambiguation(&self, n: usize) -> String {
      if n == 0 {
         return self.short().to_string();
      }
      let (f, s) = self.split_short();
      if s.is_empty() {
         return self.name.clone();
      }
      let take = f.chars().take(n).collect::<String>();
      format!("{take}...-{s}")
   }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash, Deserialize)]
pub struct NixPathSignature {
   #[serde(rename = "keyName")]
   pub key_name:  String,
   #[serde(rename = "sig")]
   pub signature: String,
}

#[derive(Debug, Clone)]
pub struct StorePath<P> {
   pub name:       StoreName,
   pub size:       u64,
   pub refs:       Vec<NodeId>,
   pub signatures: Vec<NixPathSignature>,
   pub payload:    P,
}

#[derive(Debug)]
pub struct StoreEnv<P> {
   pub store: NixStore,
   pub paths: Vec<StorePath<P>>,
   pub roots: Vec<NodeId>,
}

#[derive(Debug, Error)]
pub enum StoreError {
   #[error("running {command}")]
   Spawn {
      command: &'static str,
      #[source]
      cause:   io::Error,
   },
   #[error("{command} failed ({status}): {stderr}")]
   Failed {
      command: &'static str,
      status:  ExitStatus,
      stderr:  String,
   },
   #[error("parsing {command} output")]
   Parse {
      command: &'static str,
      #[source]
      cause:   serde_json::Error,
   },
   #[error("reading {command} output")]
   Read {
      command: &'static str,
      #[source]
      cause:   io::Error,
   },
   #[error("unexpected {command} line: {line}")]
   Line {
      command: &'static str,
      line:    String,
   },
   #[error("{0} is not built, pass --derivation to inspect its derivation")]
   NotBuilt(String),
   #[error("{0} is not a store path")]
   NotStorePath(String),
   #[error("{0} is missing from the closure")]
   MissingFromClosure(String),
}

/// Stream a Nix command's stdout into a JSON `DeserializeSeed`.
fn run_json<S, V>(command: &'static str, cmd: &mut Command, seed: S) -> Result<V, StoreError>
where
   S: for<'de> DeserializeSeed<'de, Value = V>,
{
   run_streaming(command, cmd, |stdout| {
      seed
         .deserialize(&mut serde_json::Deserializer::from_reader(stdout))
         .map_err(|cause| StoreError::Parse { command, cause })
   })
}

/// Run a Nix command and stream its stdout to `read`.
pub fn run_streaming<V, F>(
   command: &'static str,
   cmd: &mut Command,
   read: F,
) -> Result<V, StoreError>
where
   F: FnOnce(&mut BufReader<ChildStdout>) -> Result<V, StoreError>,
{
   let mut child = cmd
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .spawn()
      .map_err(|cause| StoreError::Spawn { command, cause })?;

   // Drain stderr on a separate thread so a full pipe cannot deadlock the
   // child.
   let stderr = child.stderr.take().map(|mut pipe| {
      thread::spawn(move || {
         let mut text = String::new();
         let _ = pipe.read_to_string(&mut text);
         text
      })
   });
   let failed = |status: ExitStatus| {
      let text = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
      StoreError::Failed {
         command,
         status,
         stderr: text.trim().trim_start_matches("error: ").to_string(),
      }
   };

   let Some(pipe) = child.stdout.take() else {
      let _ = child.kill();
      let _ = child.wait();
      return Err(StoreError::Read {
         command,
         cause: io::Error::other("no stdout"),
      });
   };
   let mut reader = BufReader::new(pipe);

   match read(&mut reader) {
      Ok(value) => {
         let _ = io::copy(&mut reader, &mut io::sink());
         let status = child
            .wait()
            .map_err(|cause| StoreError::Spawn { command, cause })?;
         if !status.success() {
            return Err(failed(status));
         }
         Ok(value)
      },
      Err(StoreError::Parse {
         command: parsed_cmd,
         cause,
      }) if cause.is_eof() => {
         drop(reader);
         let status = child.wait().map_err(|waiting| {
            StoreError::Spawn {
               command,
               cause: waiting,
            }
         })?;
         if !status.success() {
            return Err(failed(status));
         }
         Err(StoreError::Parse {
            command: parsed_cmd,
            cause,
         })
      },
      Err(err) => {
         drop(reader);
         let _ = child.kill();
         let _ = child.wait();
         Err(err)
      },
   }
}

#[derive(Deserialize)]
struct RawInfo {
   #[serde(rename = "narSize")]
   nar_size:   u64,
   references: Vec<String>,
   #[serde(default)]
   signatures: Vec<NixPathSignature>,
}

struct Ingested {
   size:       u64,
   refs:       Vec<NodeId>,
   signatures: Vec<NixPathSignature>,
}

/// Interned paths from one `nix path-info` call, assigning each [`NodeId`] on
/// first sight.
#[derive(Default)]
struct Closure {
   /// Top-level `storeDir` from the output.
   store_dir: String,
   ids:       HashMap<String, NodeId>,
   names:     Vec<String>,
   entries:   Vec<Option<Ingested>>,
   /// Top-level entries in output order.
   listed:    Vec<NodeId>,
   /// Original [`StoreError`] preserved across serde's string error.
   failure:   Option<StoreError>,
}

impl Closure {
   fn intern(&mut self, bare: &str) -> Result<NodeId, StoreError> {
      if bare.is_empty() || bare.contains('/') {
         return Err(StoreError::NotStorePath(bare.to_string()));
      }
      if let Some(&id) = self.ids.get(bare) {
         return Ok(id);
      }
      let id = NodeId(self.names.len());
      self.ids.insert(bare.to_string(), id);
      self.names.push(bare.to_string());
      self.entries.push(None);
      Ok(id)
   }

   fn add(&mut self, bare: String, entry: Option<RawInfo>) -> Result<(), StoreError> {
      let Some(info) = entry else {
         return Err(StoreError::NotBuilt(bare));
      };
      let id = self.intern(&bare)?;
      let mut refs = Vec::with_capacity(info.references.len());
      for reference in &info.references {
         let target = self.intern(reference)?;
         if target != id {
            refs.push(target);
         }
      }
      self.entries[id] = Some(Ingested {
         size: info.nar_size,
         refs,
         signatures: info.signatures,
      });
      self.listed.push(id);
      Ok(())
   }
}

/// Deserialize `nix path-info --json --json-format 3` (`null` means unbuilt)
/// into a [`Closure`].
struct ClosureSeed<'a>(&'a mut Closure);

impl<'de> DeserializeSeed<'de> for ClosureSeed<'_> {
   type Value = ();

   fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
   where
      D: Deserializer<'de>,
   {
      deserializer.deserialize_map(self)
   }
}

impl<'de> Visitor<'de> for ClosureSeed<'_> {
   type Value = ();

   fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      formatter.write_str("nix path-info output")
   }

   fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
   where
      A: MapAccess<'de>,
   {
      let mut info = false;
      let mut store_dir = None;
      while let Some(key) = map.next_key::<String>()? {
         match key.as_str() {
            "info" => {
               map.next_value_seed(InfoSeed(&mut *self.0))?;
               info = true;
            },
            "storeDir" => store_dir = Some(map.next_value::<String>()?),
            _ => {
               map.next_value::<IgnoredAny>()?;
            },
         }
      }
      if !info {
         return Err(A::Error::missing_field("info"));
      }
      let Some(dir) = store_dir else {
         return Err(A::Error::missing_field("storeDir"));
      };
      self.0.store_dir = dir;
      Ok(())
   }
}

struct InfoSeed<'a>(&'a mut Closure);

impl<'de> DeserializeSeed<'de> for InfoSeed<'_> {
   type Value = ();

   fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
   where
      D: Deserializer<'de>,
   {
      deserializer.deserialize_map(self)
   }
}

impl<'de> Visitor<'de> for InfoSeed<'_> {
   type Value = ();

   fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      formatter.write_str("a map of store paths to path info")
   }

   fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
   where
      A: MapAccess<'de>,
   {
      while let Some(bare) = map.next_key::<String>()? {
         let info = map.next_value::<Option<RawInfo>>()?;
         if let Err(failure) = self.0.add(bare, info) {
            let message = failure.to_string();
            self.0.failure = Some(failure);
            return Err(A::Error::custom(message));
         }
      }
      Ok(())
   }
}

struct PathInfoOpts<'a> {
   recursive:  bool,
   derivation: bool,
   impure:     bool,
   store_url:  Option<&'a str>,
   file:       Option<&'a str>,
}

fn path_info(opts: &PathInfoOpts, installables: &[String]) -> Result<Closure, StoreError> {
   let mut cmd = Command::new("nix");
   cmd.args(["path-info", "--json", "--json-format", "3"]);
   if opts.impure {
      cmd.arg("--impure");
   }
   if opts.recursive {
      cmd.arg("--recursive");
   }
   if opts.derivation {
      cmd.arg("--derivation");
   }
   if let Some(url) = opts.store_url {
      cmd.args(["--store", url]);
   }
   if let Some(file) = opts.file {
      cmd.args(["--file", file]);
   }
   cmd.args(["--extra-experimental-features", "nix-command flakes"]);
   cmd.args(installables);

   let mut closure = Closure::default();
   let parsed = run_json("nix path-info", &mut cmd, ClosureSeed(&mut closure));
   if let Some(failure) = closure.failure.take() {
      return Err(failure);
   }
   parsed?;
   Ok(closure)
}

pub struct StoreEnvOptions<'a> {
   pub derivation: bool,
   pub impure:     bool,
   pub store_url:  Option<&'a str>,
   pub file:       Option<&'a str>,
}

pub fn build_env(
   opts: &StoreEnvOptions,
   installables: &[String],
) -> Result<StoreEnv<()>, StoreError> {
   let listed = path_info(
      &PathInfoOpts {
         recursive:  false,
         derivation: opts.derivation,
         impure:     opts.impure,
         store_url:  opts.store_url,
         file:       opts.file,
      },
      installables,
   )?;
   let store = NixStore::from_path(&listed.store_dir);
   let root_names = listed
      .listed
      .iter()
      .map(|&id| listed.names[id].clone())
      .collect::<Vec<String>>();
   let root_paths = root_names
      .iter()
      .map(|name| format!("{}{name}", store.as_str()))
      .collect::<Vec<String>>();

   let closure = path_info(
      &PathInfoOpts {
         recursive:  true,
         derivation: opts.derivation,
         impure:     opts.impure,
         store_url:  opts.store_url,
         file:       None,
      },
      &root_paths,
   )?;

   let roots = root_names
      .into_iter()
      .map(|name| {
         closure
            .ids
            .get(&name)
            .copied()
            .ok_or(StoreError::MissingFromClosure(name))
      })
      .collect::<Result<Vec<NodeId>, _>>()?;

   let paths = closure
      .names
      .into_iter()
      .zip(closure.entries)
      .map(|(name, slot)| {
         let Some(entry) = slot else {
            return Err(StoreError::MissingFromClosure(name));
         };
         Ok(StorePath {
            name:       StoreName { name },
            size:       entry.size,
            refs:       entry.refs,
            signatures: entry.signatures,
            payload:    (),
         })
      })
      .collect::<Result<Vec<_>, _>>()?;

   Ok(StoreEnv {
      store,
      paths,
      roots,
   })
}

impl<P> StorePath<P> {
   pub fn with_payload<Q>(self, payload: Q) -> StorePath<Q> {
      StorePath {
         name: self.name,
         size: self.size,
         refs: self.refs,
         signatures: self.signatures,
         payload,
      }
   }
}

impl<P> StoreEnv<P> {
   #[must_use = "returns the StorePath for id"]
   pub fn get(&self, id: NodeId) -> &StorePath<P> {
      &self.paths[id]
   }

   pub fn enumerate(&self) -> impl Iterator<Item = (NodeId, &StorePath<P>)> {
      self.paths.iter().enumerate().map(|(i, sp)| (NodeId(i), sp))
   }

   pub fn all(&self) -> impl Iterator<Item = &StorePath<P>> {
      self.paths.iter()
   }

   /// Reachability bitmap from `starts`, indexed by [`NodeId`].
   #[must_use = "returns the reachability bitmap"]
   pub fn reachable(&self, starts: &[NodeId]) -> Vec<bool> {
      let mut seen = vec![false; self.paths.len()];
      let mut stack = starts.to_vec();
      while let Some(id) = stack.pop() {
         if !seen[id] {
            seen[id] = true;
            stack.extend(self.get(id).refs.iter().copied());
         }
      }
      seen
   }

   #[must_use = "returns the root StorePaths"]
   pub fn get_roots(&self) -> Vec<&StorePath<P>> {
      self.roots.iter().map(|&id| self.get(id)).collect()
   }
}

/// Render the dependency graph as a DOT string. Edges are deduplicated by short
/// name.
#[must_use = "returns the rendered DOT graph"]
pub fn to_dot<P>(env: &StoreEnv<P>) -> String {
   let mut edges = BTreeSet::<(String, String)>::new();
   for sp in &env.paths {
      for &r in &sp.refs {
         edges.insert((
            sp.name.short().to_string(),
            env.get(r).name.short().to_string(),
         ));
      }
   }
   crate::dot::render(&edges)
}
