use std::{
   env,
   io::{
      self,
      Write as _,
   },
   process::{
      Command,
      ExitStatus,
      Stdio,
   },
   time::{
      Duration,
      Instant,
   },
};

use flub::Error;

const TIMEOUT: Duration = Duration::from_secs(1);

type CmdEntry = (&'static str, &'static [&'static str]);

// Try every backend in order; spawn failures fall through to the next one. The
// missing-binary case fails fast (Command::spawn returns NotFound) so this
// costs nothing when only one of these is actually installed.
#[cfg(target_os = "linux")]
const COMMANDS: &[CmdEntry] = &[
   ("wl-copy", &[]),
   ("xsel", &["-i", "-b"]),
   ("xclip", &["-selection", "clipboard"]),
];

#[cfg(target_os = "macos")]
const COMMANDS: &[CmdEntry] = &[("pbcopy", &[])];

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const COMMANDS: &[CmdEntry] = &[];

#[derive(Debug, Error)]
pub enum ToolError {
   #[error("starting {tool}")]
   Spawn {
      tool:  &'static str,
      #[source]
      cause: io::Error,
   },
   #[error("writing to {tool}")]
   Write {
      tool:  &'static str,
      #[source]
      cause: io::Error,
   },
   #[error("waiting for {tool}")]
   Wait {
      tool:  &'static str,
      #[source]
      cause: io::Error,
   },
   #[error("{tool} failed with {status}")]
   Failed {
      tool:   &'static str,
      status: ExitStatus,
   },
   #[error("{tool} timed out")]
   TimedOut { tool: &'static str },
}

/// All clipboard tools and OSC 52 failed.
#[derive(Debug, Error)]
#[error("writing OSC 52")]
pub struct CopyError {
   pub tools: Vec<ToolError>,
   #[source]
   pub osc52: io::Error,
}

/// Delivery status from [`copy`].
pub enum Copied {
   /// Copied via an external clipboard tool.
   Confirmed,
   /// Sent via OSC 52 without terminal confirmation.
   Unconfirmed,
}

/// Copy `text` using tmux, a local clipboard tool, or OSC 52.
pub fn copy(text: &str) -> Result<Copied, CopyError> {
   // Prefer tmux so it forwards to the outer terminal, and skip local tools
   // over SSH.
   let in_tmux = env::var_os("TMUX").is_some();
   let over_ssh = env::var_os("SSH_TTY").is_some() || env::var_os("SSH_CONNECTION").is_some();
   let tools = in_tmux
      .then_some(("tmux", &["load-buffer", "-w", "-"][..]))
      .into_iter()
      .chain(COMMANDS.iter().copied().filter(|_| !over_ssh));

   let mut failures = Vec::new();
   for (tool, args) in tools {
      match run_one(tool, args, text) {
         Ok(()) => return Ok(Copied::Confirmed),
         Err(failure) => failures.push(failure),
      }
   }

   osc52(text).map(|()| Copied::Unconfirmed).map_err(|osc52| {
      CopyError {
         tools: failures,
         osc52,
      }
   })
}

/// Set the terminal clipboard via OSC 52.
fn osc52(text: &str) -> io::Result<()> {
   let mut stdout = io::stdout().lock();
   write!(stdout, "\x1b]52;c;{}\x07", base64(text.as_bytes()))?;
   stdout.flush()
}

fn base64(bytes: &[u8]) -> String {
   const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
   let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
   for chunk in bytes.chunks(3) {
      let byte = |i: usize| usize::from(chunk.get(i).copied().unwrap_or(0));
      let group = (byte(0) << 16_u32) | (byte(1) << 8_u32) | byte(2);
      for (i, shift) in [18_usize, 12, 6, 0].into_iter().enumerate() {
         out.push(if i <= chunk.len() {
            char::from(TABLE[(group >> shift) & 0x3F])
         } else {
            '='
         });
      }
   }
   out
}

fn run_one(tool: &'static str, args: &[&str], text: &str) -> Result<(), ToolError> {
   let mut child = Command::new(tool)
      .args(args)
      .stdin(Stdio::piped())
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn()
      .map_err(|cause| ToolError::Spawn { tool, cause })?;

   if let Some(mut stdin) = child.stdin.take()
      && let Err(cause) = stdin.write_all(text.as_bytes())
   {
      drop(stdin);
      let _ = child.kill();
      let _ = child.wait();
      return Err(ToolError::Write { tool, cause });
   }

   let start = Instant::now();
   loop {
      match child.try_wait() {
         Ok(Some(status)) if status.success() => return Ok(()),
         Ok(Some(status)) => return Err(ToolError::Failed { tool, status }),
         Ok(None) => {
            if start.elapsed() >= TIMEOUT {
               let _ = child.kill();
               let _ = child.wait();
               return Err(ToolError::TimedOut { tool });
            }
            std::thread::sleep(Duration::from_millis(20));
         },
         Err(cause) => return Err(ToolError::Wait { tool, cause }),
      }
   }
}
