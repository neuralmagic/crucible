use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
#[error("{name} did not start listening on {probe} within {seconds}s")]
pub struct BootTimeout {
    pub name: &'static str,
    pub probe: String,
    pub seconds: u64,
}

pub struct Sidecar {
    pub name: &'static str,
    pub boot_timeout: Duration,
    pub poll: Duration,
}

impl Sidecar {
    pub fn wait_listening(
        &self,
        probe: &str,
        mut listening: impl FnMut() -> bool,
    ) -> Result<(), BootTimeout> {
        let deadline = Instant::now() + self.boot_timeout;
        while Instant::now() < deadline {
            if listening() {
                return Ok(());
            }
            std::thread::sleep(self.poll);
        }
        Err(BootTimeout {
            name: self.name,
            probe: probe.to_owned(),
            seconds: self.boot_timeout.as_secs(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::openshell::sidecar::{BootTimeout, Sidecar};
    use std::time::Duration;

    const SIDECAR: Sidecar = Sidecar {
        name: "crucible-test",
        boot_timeout: Duration::from_secs(2),
        poll: Duration::from_millis(10),
    };

    #[test]
    fn a_listening_sidecar_is_ready_on_the_first_check() {
        let mut checks = 0;
        let ready = SIDECAR.wait_listening("127.0.0.1:1", || {
            checks += 1;
            true
        });
        assert!(ready.is_ok(), "{ready:?}");
        assert_eq!(checks, 1);
    }

    #[test]
    fn it_polls_until_the_sidecar_listens() {
        let mut checks = 0;
        let ready = SIDECAR.wait_listening("127.0.0.1:1", || {
            checks += 1;
            checks == 4
        });
        assert!(ready.is_ok(), "{ready:?}");
        assert_eq!(checks, 4);
    }

    #[test]
    fn a_sidecar_that_never_listens_times_out_naming_itself_and_its_probe() {
        let sidecar = Sidecar {
            boot_timeout: Duration::from_millis(50),
            ..SIDECAR
        };
        let mut checks = 0;
        let error = sidecar
            .wait_listening("127.0.0.1:1 and /run/x.sock", || {
                checks += 1;
                false
            })
            .unwrap_err();
        assert!(checks > 1, "polled {checks} time(s)");
        assert_eq!(
            error.to_string(),
            "crucible-test did not start listening on 127.0.0.1:1 and /run/x.sock within 0s"
        );
    }

    #[test]
    fn a_boot_timeout_names_whole_seconds() {
        assert_eq!(
            BootTimeout {
                name: "kueue SPIRE tunnel proxy",
                probe: "127.0.0.1:8854".into(),
                seconds: 30,
            }
            .to_string(),
            "kueue SPIRE tunnel proxy did not start listening on 127.0.0.1:8854 within 30s"
        );
    }

    #[test]
    fn a_zero_timeout_never_checks() {
        let sidecar = Sidecar {
            boot_timeout: Duration::ZERO,
            ..SIDECAR
        };
        let mut checks = 0;
        let ready = sidecar.wait_listening("127.0.0.1:1", || {
            checks += 1;
            true
        });
        assert!(ready.is_err());
        assert_eq!(checks, 0);
    }
}
