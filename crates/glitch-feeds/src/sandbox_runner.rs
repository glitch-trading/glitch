use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::json;

use crate::{
    Result,
    backtests::{MAX_RESULT_BYTES, Metrics, Outcome, Runner, Work},
};

pub(crate) struct SandboxRunner(pub Option<PathBuf>);

#[derive(Deserialize)]
struct Report {
    data_sha256: Option<String>,
    result: Option<Metrics>,
    error: Option<String>,
}

impl Runner for SandboxRunner {
    fn run(&self, work: Work<'_>) -> Outcome {
        let spot = work.archive.spot;
        match self.run_trial(work) {
            Ok(report) => Outcome {
                data_sha256: report.data_sha256,
                log: if report.result.is_some() && spot {
                    "Native hourly paper replay used synced spot prices without perpetual funding. No mismatch at sampled cutoffs.".into()
                } else if report.result.is_some() {
                    "Native hourly paper replay completed. No mismatch at sampled cutoffs.".into()
                } else {
                    String::new()
                },
                result: report.result.ok_or_else(|| {
                    report
                        .error
                        .unwrap_or_else(|| "invalid sandbox supervisor response".into())
                }),
            },
            Err(error) => Outcome {
                data_sha256: None,
                log: String::new(),
                result: Err(error.to_string()),
            },
        }
    }
}

impl SandboxRunner {
    fn run_trial(&self, work: Work<'_>) -> Result<Report> {
        let interpreter =
            self.0.as_ref().filter(|path| path.is_absolute()).ok_or(
                "sandbox supervisor unavailable: configure absolute GLITCH_BACKTEST_PYTHON",
            )?;
        if (work.check_cancel)()? {
            return Err("backtest cancelled".into());
        }

        let mut input = tempfile::NamedTempFile::new()?;
        serde_json::to_writer(
            &mut input,
            &json!({
                "root": work.archive_root,
                "archive": work.archive,
                "request": work.request,
                "fee_bps": work.request.fee_bps.to_string(),
                "source": work.source,
            }),
        )?;
        input.flush()?;
        let mut command = Command::new(interpreter);
        command
            .args(["-I", "-B", "-m", "glitch.sandbox._feeds"])
            .arg(input.path());
        supervise(
            &mut command,
            work.check_cancel,
            Duration::from_secs(130),
            Duration::from_secs(2),
            (MAX_RESULT_BYTES + 32 * 1024) as u64,
        )
    }
}

fn supervise(
    command: &mut Command,
    check_cancel: &dyn Fn() -> Result<bool>,
    deadline: Duration,
    grace: Duration,
    max_bytes: u64,
) -> Result<Report> {
    let mut output = tempfile::tempfile()?;
    let mut child = command
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::from(output.try_clone()?))
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "sandbox supervisor unavailable: could not launch configured Python")?;
    let started = Instant::now();
    let mut lease = child.stdin.take();
    let mut stop = None;
    let status: Result<_> = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Err(error) => break Err(error.into()),
            Ok(None) => {}
        }
        if let Some((since, _)) = &stop {
            if Instant::now().duration_since(*since) >= grace {
                if let Err(error) = child.kill()
                    && child.try_wait()?.is_none()
                {
                    return Err(error.into());
                }
                break Ok(child.wait()?);
            }
        } else {
            let reason = match output.metadata() {
                Ok(metadata) if metadata.len() > max_bytes => {
                    Err("sandbox supervisor response exceeds storage limit".into())
                }
                Ok(_) if started.elapsed() >= deadline => {
                    Err("sandbox supervisor exceeded its deadline".into())
                }
                Ok(_) => check_cancel(),
                Err(error) => Err(error.into()),
            };
            if !matches!(reason, Ok(false)) {
                drop(lease.take());
                stop = Some((Instant::now(), reason));
            }
        }
        thread::sleep(Duration::from_millis(25));
    };
    drop(lease);
    if status.is_err() {
        thread::sleep(grace);
        if let Err(error) = child.kill()
            && child.try_wait()?.is_none()
        {
            return Err(error.into());
        }
        child.wait()?;
    }
    let status = status?;
    if let Some((_, reason)) = stop {
        reason?;
    }
    if !status.success() {
        return Err("sandbox supervisor exited without a report; verify the installed glitch wheel and runtime".into());
    }
    output.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    output.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err("sandbox supervisor response exceeds storage limit".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid sandbox supervisor response".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    fn execute(script: &str) -> Result<Report> {
        supervise(
            &mut shell(script),
            &|| Ok(false),
            Duration::from_secs(2),
            Duration::from_millis(300),
            64,
        )
    }

    #[test]
    fn rejects_nonzero_exit_and_oversized_output() {
        assert!(
            matches!(execute("exit 7"), Err(error) if error.to_string().contains("exited without a report"))
        );
        assert!(
            matches!(execute("printf '%080d' 0"), Err(error) if error.to_string().contains("exceeds storage limit"))
        );
    }

    #[test]
    fn starts_with_clean_environment() -> Result<()> {
        let mut command = shell(
            r#"test -z "${GLITCH_TEST_CANARY+x}" && test -z "${GITHUB_ACTIONS+x}" || exit 9
            printf '%s' '{"error":"clean"}'"#,
        );
        command.env("GLITCH_TEST_CANARY", "present before env_clear");
        let result = supervise(
            &mut command,
            &|| Ok(false),
            Duration::from_secs(2),
            Duration::from_millis(300),
            1024,
        );
        assert_eq!(result?.error.as_deref(), Some("clean"));
        Ok(())
    }

    #[test]
    fn cancelling_closes_lease_and_receives_cleanup_report() -> Result<()> {
        let polls = Cell::new(0);
        let mut command = shell(
            r#"read -r unused || :
            printf '%s' '{"error":"cooperative cleanup"}'"#,
        );
        let report = supervise(
            &mut command,
            &|| {
                polls.set(polls.get() + 1);
                Ok(polls.get() > 2)
            },
            Duration::from_secs(2),
            Duration::from_millis(300),
            1024,
        )?;
        assert_eq!(report.error.as_deref(), Some("cooperative cleanup"));
        Ok(())
    }

    #[test]
    fn deadline_offers_cleanup_before_forced_termination() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let marker = directory.path().join("closed");
        let mut command = shell(
            r#"read -r unused || :
            printf stopped > "$1"
            exec /bin/sleep 10"#,
        );
        command.arg("test").arg(&marker);
        let result = supervise(
            &mut command,
            &|| Ok(false),
            Duration::from_millis(100),
            Duration::from_millis(400),
            1024,
        );
        assert!(
            matches!(result, Err(error) if error.to_string() == "sandbox supervisor exceeded its deadline")
        );
        assert_eq!(std::fs::read_to_string(marker)?, "stopped");
        Ok(())
    }
}
