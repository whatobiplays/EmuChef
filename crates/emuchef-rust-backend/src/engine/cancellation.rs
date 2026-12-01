use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock, Weak,
};

/// Shared cancellation state for one Engine invocation.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    requested: Arc<AtomicBool>,
}

impl CancellationToken {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Reports whether the Engine has received a cancellation request.
    pub fn is_requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    pub(crate) fn request(&self) -> bool {
        !self.requested.swap(true, Ordering::AcqRel)
    }
}

pub(crate) struct SignalRegistration {
    router: Arc<SignalRouter>,
    token: Weak<AtomicBool>,
}

impl Drop for SignalRegistration {
    fn drop(&mut self) {
        let mut active = self
            .router
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active
            .as_ref()
            .is_some_and(|current| Weak::ptr_eq(current, &self.token))
        {
            *active = None;
        }
    }
}

struct SignalRouter {
    active: Mutex<Option<Weak<AtomicBool>>>,
    handler_installed: OnceLock<Result<(), String>>,
}

impl SignalRouter {
    fn install(self: &Arc<Self>) -> Result<(), String> {
        self.handler_installed
            .get_or_init(|| {
                let router = Arc::clone(self);
                ctrlc::set_handler(move || router.request_active())
                    .map_err(|error| error.to_string())
            })
            .clone()
    }

    fn register(self: &Arc<Self>, token: &CancellationToken) -> Result<SignalRegistration, String> {
        self.install()?;
        let token = Arc::downgrade(&token.requested);
        *self
            .active
            .lock()
            .map_err(|_| "CLI signal route lock was poisoned".to_owned())? = Some(token.clone());
        Ok(SignalRegistration {
            router: Arc::clone(self),
            token,
        })
    }

    fn request_active(&self) {
        let active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(Weak::upgrade);
        let Some(requested) = active else {
            std::process::exit(130);
        };

        if requested.swap(true, Ordering::AcqRel) {
            std::process::exit(130);
        }
    }
}

pub(crate) fn register_cli_signals(
    token: &CancellationToken,
) -> Result<SignalRegistration, String> {
    static ROUTER: OnceLock<Arc<SignalRouter>> = OnceLock::new();
    let router = Arc::clone(ROUTER.get_or_init(|| {
        Arc::new(SignalRouter {
            active: Mutex::new(None),
            handler_installed: OnceLock::new(),
        })
    }));
    router.register(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_stale_registration_preserves_the_replacement_route() {
        let router = Arc::new(SignalRouter {
            active: Mutex::new(None),
            handler_installed: OnceLock::new(),
        });
        router
            .handler_installed
            .set(Ok(()))
            .expect("test signal handler is already installed");

        let first_token = CancellationToken::new();
        let first_registration = router
            .register(&first_token)
            .expect("register first invocation");
        let second_token = CancellationToken::new();
        let second_registration = router
            .register(&second_token)
            .expect("register replacement invocation");

        drop(first_registration);
        router.request_active();
        assert!(!first_token.is_requested());
        assert!(second_token.is_requested());

        drop(second_registration);
        assert!(router.active.lock().unwrap().is_none());
    }
}
