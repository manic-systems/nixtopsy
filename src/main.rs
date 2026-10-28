use std::{
   env,
   fs,
   io::{
      self,
      Write as _,
   },
   path::{
      Path,
      PathBuf,
   },
};

use misstep::{
   Result,
   ResultExt as _,
   bail,
};
use nixtopsy::{
   hrfsize::SizeUnits,
   json,
   stats::calculate_path_stats,
   store::{
      StoreEnvOptions,
      build_env,
      to_dot,
   },
   tui::{
      self,
      Generation,
   },
};
use pound::Parse;

/// Interactively dissect your Nix closures.
#[derive(Parse, Debug)]
#[pound(
   name = "nixtopsy",
   version = env!("CARGO_PKG_VERSION"),
   after_help = "Keybindings:
  hjkl/Arrow Keys : Navigate
  w               : Open why-depends modal
  /               : Open search modal
  s               : Change sort order
  r               : Toggle references / retained view
  g               : Show GC roots keeping the path alive
  y               : Yank selected path to clipboard
  ?               : Show help
  q/Esc           : Quit / close modal"
)]
struct Opts {
   /// A store path or a flake reference, defaulting to the user and system
   /// profiles.
   #[pound(value_name = "INSTALLABLE")]
   installables: Vec<String>,
   /// The URL of the Nix store, e.g. "daemon" or a binary cache URL.
   ///
   /// See "nix help-stores" for supported store types and settings.
   #[pound(long, value_name = "STORE")]
   store:        Option<String>,
   /// Interpret installables as attribute paths relative to the Nix expression
   /// in FILE.
   #[pound(long, value_name = "FILE")]
   file:         Option<String>,
   /// Operate on the store derivation rather than its outputs.
   #[pound(long)]
   derivation:   bool,
   /// Allow access to mutable paths and repositories.
   #[pound(long)]
   impure:       bool,
   /// Show sizes in SI units (KB, MB, GB) instead of binary (KiB, MiB, GiB).
   #[pound(long)]
   si:           bool,
   /// Print the dependency graph in dot format.
   #[pound(long, conflicts_with = json)]
   dot:          bool,
   /// Print path sizes, references, and dominators as JSON.
   #[pound(long)]
   json:         bool,
   /// Load all generations of PROFILE, e.g. /nix/var/nix/profiles/system.
   #[pound(long, value_name = "PROFILE", conflicts_with = file)]
   profile:      Option<PathBuf>,
}

fn default_roots() -> Vec<String> {
   let mut candidates = Vec::<PathBuf>::new();

   if let Some(home) = env::var_os("HOME") {
      candidates.push(PathBuf::from(&home).join(".nix-profile"));
   }
   if let Some(xdg_state) = env::var_os("XDG_STATE_HOME") {
      let p = PathBuf::from(xdg_state);
      candidates.push(p.join("nix/profile"));
      candidates.push(p.join("nix/profiles/home-manager"));
   } else if let Some(home) = env::var_os("HOME") {
      let p = PathBuf::from(home).join(".local/state");
      candidates.push(p.join("nix/profile"));
      candidates.push(p.join("nix/profiles/home-manager"));
   }
   candidates.push(PathBuf::from("/var/run/current-system"));

   candidates
      .into_iter()
      .filter(is_valid_root)
      .filter_map(|p| p.into_os_string().into_string().ok())
      .collect()
}

fn is_valid_root(path: &PathBuf) -> bool {
   // It has to be a directory AND symlink, since nix interprets a plain
   // directory as a flake.
   let Ok(meta) = fs::symlink_metadata(path) else {
      return false;
   };
   if !meta.file_type().is_symlink() {
      return false;
   }
   fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// List `<name>-<N>-link` generations beside `profile`, oldest first.
fn profile_generations(profile: &Path) -> Result<Vec<Generation>> {
   let Some(base) = profile.file_name().and_then(|n| n.to_str()) else {
      bail!("{} is not a profile path", profile.display());
   };
   let dir = profile
      .parent()
      .filter(|p| !p.as_os_str().is_empty())
      .unwrap_or_else(|| Path::new("."));
   let current =
      fs::read_link(profile).with_context(|| format!("reading profile {}", profile.display()))?;

   let mut generations = Vec::new();
   let entries = fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))?;
   for entry in entries {
      let link = entry
         .with_context(|| format!("listing {}", dir.display()))?
         .path();
      let Some(file) = link.file_name().and_then(|n| n.to_str()) else {
         continue;
      };
      let Some(number) = file
         .strip_prefix(base)
         .and_then(|rest| rest.strip_prefix('-')?.strip_suffix("-link"))
         .and_then(|n| n.parse::<u64>().ok())
      else {
         continue;
      };

      let resolved =
         fs::canonicalize(&link).with_context(|| format!("resolving {}", link.display()))?;
      let Some(target) = resolved.to_str() else {
         bail!("{} is not UTF-8", resolved.display());
      };
      generations.push(Generation {
         path: target.to_string(),
         number,
         current: current.file_name().and_then(|n| n.to_str()) == Some(file),
      });
   }

   if generations.is_empty() {
      bail!("no generations of {base} in {}", dir.display());
   }
   generations.sort_unstable_by_key(|generation| generation.number);
   Ok(generations)
}

fn main() -> Result<()> {
   caress::handle(Opts::SPEC);

   let mut opts = Opts::parse();

   let generations = match &opts.profile {
      Some(profile) => profile_generations(profile)?,
      None => Vec::new(),
   };
   opts
      .installables
      .extend(generations.iter().map(|generation| generation.path.clone()));

   let installables = if opts.installables.is_empty() {
      let roots = default_roots();
      if roots.is_empty() {
         bail!("no store path given, and no default profile exists");
      }
      roots
   } else {
      opts.installables
   };

   let seo = StoreEnvOptions {
      derivation: opts.derivation,
      impure:     opts.impure,
      store_url:  opts.store.as_deref(),
      file:       opts.file.as_deref(),
   };

   let closure = build_env(&seo, &installables).context("loading the closure")?;
   let env = calculate_path_stats(closure);

   if opts.dot || opts.json {
      let mut stdout = io::stdout().lock();
      let written = if opts.dot {
         writeln!(stdout, "{}", to_dot(&env))
      } else {
         json::write(&env, &mut stdout)
      };
      // Ignore broken pipe when a downstream reader exits early.
      return match written {
         Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
         other => other.context("writing to stdout").erase(),
      };
   }

   let units = if opts.si {
      SizeUnits::Si
   } else {
      SizeUnits::Binary
   };
   let local_store = opts.store.is_none();
   tui::run(env, units, &generations, local_store).context("running the terminal interface")?;
   Ok(())
}
