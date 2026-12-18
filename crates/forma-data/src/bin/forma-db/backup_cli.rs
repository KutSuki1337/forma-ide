use forma_data::database_backup::{copy_snapshot, Cancellation, Error as SnapshotError, Limits};
use std::{io::Write, path::PathBuf};

type Error = Box<dyn std::error::Error>;
pub(super) fn run(
    action: &str,
    source: PathBuf,
    destination: PathBuf,
    limits: Limits,
    out: &mut impl Write,
) -> Result<(), Error> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let cancelled = Cancellation::default();
    let token = cancelled.clone();
    let report = rt
        .block_on(async move {
            let mut task = tokio::task::spawn_blocking(move || {
                copy_snapshot(&source, &destination, limits, &token, |_| {})
            });
            tokio::select! {
                biased;
                signal=tokio::signal::ctrl_c()=>{
                    if signal.is_ok(){cancelled.cancel();}
                    task.await
                }
                result=&mut task=>result,
            }
        })
        .map_err(|_| "snapshot worker ended unexpectedly; inspect requested output")??;
    let verb = if action == "backup" {
        "backed up"
    } else {
        "restored"
    };
    writeln!(
        out,
        "{verb}; pages={}; bytes={}",
        report.pages, report.bytes
    )?;
    Ok(())
}
pub(super) fn exit_cancelled(error: &Error) -> bool {
    error.downcast_ref::<SnapshotError>() == Some(&SnapshotError::Cancelled)
}
