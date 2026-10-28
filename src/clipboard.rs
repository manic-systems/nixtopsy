use std::{
   env,
   io::{
      self,
      Write as _,
   },
   process::{
      Command,
      Stdio,
   },
   time::{
      Duration,
      Instant,
   },
};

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

/// Delivery status from [`copy`].
pub enum Copied {
   /// Copied via an external clipboard tool.
   Confirmed,
   /// Sent via OSC 52 without terminal confirmation.
   Unconfirmed,
}

/// Copy `text` using tmux, a local clipboard tool, or OSC 52.
pub fn copy(text: &str) -> Result<Copied, Vec<String>> {
   // Prefer tmux so it forwards to the outer terminal, and skip local tools over
   // SSH.
   let in_tmux = env::var_os("TMUX").is_some();
   let over_ssh = env::var_os("SSH_TTY").is_some() || env::var_os("SSH_CONNECTION").is_some();
   let tools = in_tmux
      .then_some(("tmux", &["load-buffer", "-w", "-"][..]))
      .into_iter()
      .chain(COMMANDS.iter().copied().filter(|_| !over_ssh));

   let mut errs = Vec::new();
   for (cmd, args) in tools {
      match run_one(cmd, args, text) {
         Ok(()) => return Ok(Copied::Confirmed),
         Err(e) => errs.push(format!("Running ({cmd:?}, {args:?}) {e}.")),
      }
   }

   osc52(text).map(|()| Copied::Unconfirmed).map_err(|e| {
      errs.push(format!("Writing OSC 52 failed with exception: {e}."));
      errs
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

fn run_one(cmd: &str, args: &[&str], text: &str) -> Result<(), String> {
   let mut child = Command::new(cmd)
      .args(args)
      .stdin(Stdio::piped())
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn()
      .map_err(|e| format!("failed with exception: {e}"))?;

   if let Some(mut stdin) = child.stdin.take() {
      stdin
         .write_all(text.as_bytes())
         .map_err(|e| format!("failed with exception: {e}"))?;
   }

   let start = Instant::now();
   loop {
      match child.try_wait() {
         Ok(Some(status)) if status.success() => return Ok(()),
         Ok(Some(status)) => {
            return Err(format!(
               "failed with exit code {}",
               status.code().unwrap_or(-1)
            ));
         },
         Ok(None) => {
            if start.elapsed() >= TIMEOUT {
               let _ = child.kill();
               return Err("timed out".to_string());
            }
            std::thread::sleep(Duration::from_millis(20));
         },
         Err(e) => return Err(format!("failed with exception: {e}")),
      }
   }
}
