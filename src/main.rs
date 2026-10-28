use std::{
   env,
   error::Error,
   fs,
   path::{
      Path,
      PathBuf,
   },
   process::ExitCode,
};

use nixtopsy::{
   hrfsize::SizeUnits,
   stats::calculate_path_stats,
   store::{
      StoreEnvOptions,
      build_env,
      to_dot,
   },
   tui,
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
   #[pound(long)]
   dot:          bool,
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

/// `(store path, label)` per `<name>-<N>-link` beside `profile`, oldest first.
fn profile_generations(
   profile: &Path,
) -> Result<Vec<(String, String)>, Box<dyn Error + Send + Sync>> {
   let Some(base) = profile.file_name().and_then(|n| n.to_str()) else {
      return Err(format!("{} is not a profile path", profile.display()).into());
   };
   let dir = profile
      .parent()
      .filter(|p| !p.as_os_str().is_empty())
      .unwrap_or_else(|| Path::new("."));
   let current =
      fs::read_link(profile).map_err(|e| format!("reading profile {}: {e}", profile.display()))?;

   let mut generations = Vec::new();
   let entries = fs::read_dir(dir).map_err(|e| format!("listing {}: {e}", dir.display()))?;
   for entry in entries {
      let link = entry?.path();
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
         fs::canonicalize(&link).map_err(|e| format!("resolving {}: {e}", link.display()))?;
      let Some(target) = resolved.to_str() else {
         return Err(format!("{} is not UTF-8", resolved.display()).into());
      };
      let mut label = format!("#{number}");
      if current.file_name().and_then(|n| n.to_str()) == Some(file) {
         label.push_str(" (current)");
      }
      generations.push((number, target.to_string(), label));
   }

   if generations.is_empty() {
      return Err(format!("no generations of {} in {}", base, dir.display()).into());
   }
   generations.sort_unstable_by_key(|&(number, ..)| number);
   Ok(generations
      .into_iter()
      .map(|(_, path, label)| (path, label))
      .collect())
}

fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
   let mut opts = Opts::parse();

   let generations = match &opts.profile {
      Some(profile) => profile_generations(profile)?,
      None => Vec::new(),
   };
   opts
      .installables
      .extend(generations.iter().map(|(path, _)| path.clone()));

   let installables = if opts.installables.is_empty() {
      let roots = default_roots();
      if roots.is_empty() {
         return Err("No store path given.".into());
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

   let closure = build_env(&seo, &installables)?;
   let env = calculate_path_stats(&closure);

   if opts.dot {
      println!("{}", to_dot(&env));
      return Ok(());
   }

   let units = if opts.si {
      SizeUnits::Si
   } else {
      SizeUnits::Binary
   };
   tui::run(env, units, &generations)?;
   Ok(())
}

fn main() -> ExitCode {
   caress::handle(Opts::SPEC);

   match run() {
      Ok(()) => ExitCode::SUCCESS,
      Err(e) => {
         eprintln!("Error: {e}");
         ExitCode::FAILURE
      },
   }
}
