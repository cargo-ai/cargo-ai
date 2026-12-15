//! Shared foreground command lifetime for interpreted and generated actions.
use std::io;
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::time::{timeout, timeout_at, Instant};

#[cfg(unix)]
#[path = "foreground_unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "foreground_windows.rs"]
mod platform;

#[cfg(windows)]
#[doc(hidden)]
pub fn dispatch_windows_helper() {
    platform::dispatch_helper();
}

#[cfg(cargo_ai_cli)]
static CANCEL: tokio::sync::Notify = tokio::sync::Notify::const_new();
#[cfg(cargo_ai_cli)]
static UNCONFIRMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(cargo_ai_cli)]
pub(crate) fn cancel() {
    CANCEL.notify_waiters();
}

#[cfg(cargo_ai_cli)]
pub(crate) fn cleanup_confirmed() -> bool {
    !UNCONFIRMED.load(std::sync::atomic::Ordering::Acquire)
}

// Setup can fail before there is a Foreground to drop. A later successful
// command must not erase that uncertainty in the invocation's final response.
fn cleanup_unconfirmed() {
    #[cfg(cargo_ai_cli)]
    if crate::commands::machine::selected() {
        UNCONFIRMED.store(true, std::sync::atomic::Ordering::Release);
    }
}

pub(crate) struct Foreground {
    child: Child,
    guard: platform::Guard,
    deadline: Instant,
    settled: bool,
}

fn canceled() -> bool {
    #[cfg(cargo_ai_cli)]
    return crate::commands::machine::canceled();
    #[cfg(not(cargo_ai_cli))]
    false
}

pub(crate) async fn spawn(command: &mut Command, remaining: Duration) -> io::Result<Foreground> {
    let deadline = Instant::now() + remaining;
    if canceled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    let spawned = platform::spawn(command, deadline);
    #[cfg(windows)]
    let spawned = platform::spawn(command, deadline).await;
    #[cfg(cargo_ai_cli)]
    let spawned = spawned.inspect_err(|error| {
        if crate::commands::machine::selected() && error.kind() == io::ErrorKind::TimedOut {
            crate::commands::machine::record_process_error(error);
        }
    });
    let (child, guard) = spawned?;
    Ok(Foreground {
        child,
        guard,
        deadline,
        settled: false,
    })
}

async fn capture(mut reader: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    #[cfg(cargo_ai_cli)]
    if crate::commands::machine::selected() {
        return crate::commands::machine_process::bounded_read(reader).await;
    }
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await?;
    Ok(bytes)
}

async fn output(child: &mut Child) -> io::Result<Output> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Missing stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("Missing stderr"))?;
    let (status, stdout, stderr) =
        tokio::try_join!(child.wait(), capture(stdout), capture(stderr))?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

impl Foreground {
    async fn collect(&mut self) -> io::Result<Output> {
        let wait = timeout_at(self.deadline, output(&mut self.child));
        #[cfg(cargo_ai_cli)]
        let result = {
            let canceled = CANCEL.notified();
            tokio::pin!(canceled);
            canceled.as_mut().enable();
            if crate::commands::machine::canceled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            tokio::select! {
                result = wait => result,
                _ = canceled => return Err(io::ErrorKind::Interrupted.into()),
            }
        };
        #[cfg(not(cargo_ai_cli))]
        let result = wait.await;
        result.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
    }

    pub(crate) async fn wait(mut self) -> io::Result<Output> {
        let result = self.collect().await;
        if result.is_err() {
            self.guard.stop();
        }
        let mut reaped = matches!(
            timeout(Duration::from_millis(350), self.child.wait()).await,
            Ok(Ok(_))
        );
        if !reaped {
            reaped = matches!(
                timeout(Duration::from_millis(100), self.child.kill()).await,
                Ok(Ok(()))
            );
        }
        self.settled = self.guard.terminate().is_ok() && reaped;
        #[cfg(cargo_ai_cli)]
        if crate::commands::machine::selected() {
            if let Err(error) = &result {
                crate::commands::machine::record_process_error(error);
            }
        }
        if !self.settled {
            let reason = match &result {
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    "Command timed out. Foreground cleanup unconfirmed"
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    "Command interrupted. Foreground cleanup unconfirmed"
                }
                _ => "Foreground cleanup unconfirmed",
            };
            return Err(io::Error::other(reason));
        }
        result
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        if !self.settled {
            self.guard.stop();
            cleanup_unconfirmed();
        }
    }
}
