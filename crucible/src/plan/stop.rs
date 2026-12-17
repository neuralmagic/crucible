use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::signal::unix::{SignalKind, signal};

#[derive(Debug, thiserror::Error)]
#[error("installing the run's stop signal handler")]
pub struct StopHandlerError(#[from] std::io::Error);

pub(crate) struct StopSignal(Arc<AtomicBool>);

impl StopSignal {
    pub(crate) fn install(on_signal: Option<fn()>) -> Result<Self, StopHandlerError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()?;
        let (mut interrupt, mut terminate) = {
            let _entered = runtime.enter();
            (
                signal(SignalKind::interrupt())?,
                signal(SignalKind::terminate())?,
            )
        };
        let requested = Arc::new(AtomicBool::new(false));
        let stop = requested.clone();
        std::thread::Builder::new()
            .name("stop-signal".to_owned())
            .spawn(move || {
                runtime.block_on(async move {
                    loop {
                        let kind = tokio::select! {
                            Some(()) = interrupt.recv() => SignalKind::interrupt(),
                            Some(()) = terminate.recv() => SignalKind::terminate(),
                            else => return,
                        };
                        let repeated = stop.swap(true, Ordering::SeqCst);
                        crate::deadline::terminate_live_children();
                        if let Some(on_signal) = on_signal {
                            on_signal();
                        }
                        if repeated {
                            std::process::exit(128 + kind.as_raw_value());
                        }
                        eprintln!("[crucible] stopping the run; signal again to exit now");
                    }
                })
            })?;
        Ok(Self(requested))
    }

    pub(crate) fn requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}
