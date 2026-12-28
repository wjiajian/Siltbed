//! Platform user-presence verification (§2.3, §12.1).
//!
//! Security invariants:
//! - On macOS, uses `LAContext` + `LAPolicy::DeviceOwnerAuthentication` (Touch ID with fallback to
//!   the macOS login password).
//! - Every `verify()` call creates a brand-new `LAContext` and disables Touch ID reuse so prior
//!   authentications are never silently carried over.
//! - The Objective-C reply block completes a single-use `oneshot` sender so it can settle at most
//!   once and never blocks the main thread.
//! - Dropping a pending `verify()` future (manual end-verification or window close) immediately
//!   invalidates the active `LAContext` so the macOS system sheet is dismissed.
//! - Non-macOS targets unconditionally return [`PresenceOutcome::Unavailable`].
//! - There is NO bypass flag, environment variable, Cargo feature, or debug shortcut.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use siltbed_app::{PresenceCheck, PresenceFuture, PresenceOutcome};
use tokio::sync::oneshot;

// Apple `LAError` integer codes (`LocalAuthentication/LAError.h`).
pub const LA_ERROR_AUTHENTICATION_FAILED: isize = -1;
pub const LA_ERROR_USER_CANCEL: isize = -2;
pub const LA_ERROR_USER_FALLBACK: isize = -3;
pub const LA_ERROR_SYSTEM_CANCEL: isize = -4;
pub const LA_ERROR_PASSCODE_NOT_SET: isize = -5;
pub const LA_ERROR_BIOMETRY_NOT_AVAILABLE: isize = -6;
pub const LA_ERROR_BIOMETRY_NOT_ENROLLED: isize = -7;
pub const LA_ERROR_BIOMETRY_LOCKOUT: isize = -8;
pub const LA_ERROR_APP_CANCEL: isize = -9;
pub const LA_ERROR_INVALID_CONTEXT: isize = -10;
pub const LA_ERROR_NOT_INTERACTIVE: isize = -1004;

/// Map a macOS `LAError` code to [`PresenceOutcome`] (§12.1).
///
/// User/system/app cancellation and authentication failure map to `Cancelled`.
/// Missing passcode, unavailable/unenrolled biometry, non-interactive session, or any unknown
/// error code fail closed as `Unavailable`.
pub const fn map_la_error_code(code: isize) -> PresenceOutcome {
    match code {
        LA_ERROR_AUTHENTICATION_FAILED
        | LA_ERROR_USER_CANCEL
        | LA_ERROR_USER_FALLBACK
        | LA_ERROR_SYSTEM_CANCEL
        | LA_ERROR_APP_CANCEL
        | LA_ERROR_INVALID_CONTEXT => PresenceOutcome::Cancelled,
        // `PasscodeNotSet`, `BiometryNotAvailable`, `BiometryNotEnrolled`, `BiometryLockout`,
        // `NotInteractive`, and any unknown/unexpected error code all fail closed as `Unavailable`.
        _ => PresenceOutcome::Unavailable,
    }
}

/// Map the result of `evaluatePolicy:localizedReason:reply:` to [`PresenceOutcome`].
pub const fn map_eval_reply(success: bool, error_code: Option<isize>) -> PresenceOutcome {
    if success {
        return PresenceOutcome::Verified;
    }
    match error_code {
        Some(code) => map_la_error_code(code),
        None => PresenceOutcome::Cancelled,
    }
}

/// Map the result of `canEvaluatePolicy:error:` failure to [`PresenceOutcome`].
pub const fn map_can_evaluate_error(error_code: Option<isize>) -> PresenceOutcome {
    match error_code {
        Some(code) => match map_la_error_code(code) {
            PresenceOutcome::Cancelled => PresenceOutcome::Cancelled,
            PresenceOutcome::Unavailable | PresenceOutcome::Verified => {
                PresenceOutcome::Unavailable
            }
        },
        None => PresenceOutcome::Unavailable,
    }
}

/// Single-shot completion wrapper guaranteeing a callback can resolve the waiter at most once.
pub(crate) struct OnceResponder {
    tx: Mutex<Option<oneshot::Sender<PresenceOutcome>>>,
}

impl OnceResponder {
    pub(crate) fn pair() -> (Arc<Self>, oneshot::Receiver<PresenceOutcome>) {
        let (tx, rx) = oneshot::channel();
        (
            Arc::new(Self {
                tx: Mutex::new(Some(tx)),
            }),
            rx,
        )
    }

    pub(crate) fn complete(&self, outcome: PresenceOutcome) -> bool {
        let sender = self
            .tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(tx) = sender {
            let _ = tx.send(outcome);
            true
        } else {
            false
        }
    }
}

pub(crate) trait Invalidatable: Send + Sync {
    fn invalidate(&self);
}

#[derive(Default)]
pub(crate) struct ActiveContextRegistry {
    next_id: AtomicU64,
    active: Mutex<HashMap<u64, Arc<dyn Invalidatable>>>,
}

impl ActiveContextRegistry {
    pub(crate) fn register(self: &Arc<Self>, ctx: Arc<dyn Invalidatable>) -> ActiveContextGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, Arc::clone(&ctx));
        ActiveContextGuard {
            registry: Arc::clone(self),
            id,
            ctx,
            invalidated: false,
        }
    }

    pub(crate) fn invalidate_all(&self) {
        let drained: Vec<Arc<dyn Invalidatable>> = {
            let mut guard = self.active.lock().unwrap_or_else(PoisonError::into_inner);
            guard.drain().map(|(_, ctx)| ctx).collect()
        };
        for ctx in drained {
            ctx.invalidate();
        }
    }

    #[cfg(test)]
    pub(crate) fn active_count(&self) -> usize {
        self.active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// Drop guard that ALWAYS invalidates the associated context when dropped (whether because the
/// verification future was cancelled/dropped or because it completed normally).
pub(crate) struct ActiveContextGuard {
    registry: Arc<ActiveContextRegistry>,
    id: u64,
    ctx: Arc<dyn Invalidatable>,
    invalidated: bool,
}

impl ActiveContextGuard {
    pub(crate) fn finish(mut self) {
        self.invalidate_now();
    }

    fn invalidate_now(&mut self) {
        if self.invalidated {
            return;
        }
        self.invalidated = true;
        self.registry
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
        self.ctx.invalidate();
    }
}

impl Drop for ActiveContextGuard {
    fn drop(&mut self) {
        self.invalidate_now();
    }
}

/// Real platform presence verifier used by the desktop shell.
#[derive(Default)]
pub struct PlatformPresenceCheck {
    registry: Arc<ActiveContextRegistry>,
}

impl PlatformPresenceCheck {
    pub fn new() -> Self {
        Self {
            registry: Arc::new(ActiveContextRegistry::default()),
        }
    }

    /// Immediately invalidate every in-flight `LAContext` (e.g., on manual end-verification or
    /// window close) so any open macOS authentication prompt disappears immediately (§12.1).
    pub fn invalidate_all(&self) {
        self.registry.invalidate_all();
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::sync::Arc;

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSError, NSString};
    use objc2_local_authentication::{LAContext, LAPolicy};
    use siltbed_app::PresenceOutcome;

    use super::{
        ActiveContextRegistry, Invalidatable, OnceResponder, map_can_evaluate_error, map_eval_reply,
    };

    struct MacContext {
        inner: Retained<LAContext>,
    }

    // SAFETY: `LAContext::invalidate` is thread-safe per Apple's LocalAuthentication
    // documentation, and `Retained<LAContext>` uses atomic Objective-C reference counting.
    // We only share `MacContext` across threads to call `invalidate()` and drop the reference.
    #[allow(unsafe_code)]
    unsafe impl Send for MacContext {}
    #[allow(unsafe_code)]
    unsafe impl Sync for MacContext {}

    impl Invalidatable for MacContext {
        fn invalidate(&self) {
            // SAFETY: `LAContext::invalidate` is safe to invoke on a valid `LAContext` instance
            // from any thread; calling it repeatedly is a documented no-op.
            #[allow(unsafe_code)]
            unsafe {
                self.inner.invalidate();
            }
        }
    }

    fn start_macos_evaluation(
        registry: &Arc<ActiveContextRegistry>,
        prompt: &str,
    ) -> Result<
        (
            super::ActiveContextGuard,
            tokio::sync::oneshot::Receiver<PresenceOutcome>,
        ),
        PresenceOutcome,
    > {
        let context: Retained<LAContext> = {
            // SAFETY: Allocates and initializes a fresh Objective-C `LAContext` instance.
            #[allow(unsafe_code)]
            unsafe {
                LAContext::new()
            }
        };

        // Ensure macOS never silently reuses a previous Touch ID unlock across calls (§12.1).
        // SAFETY: `setTouchIDAuthenticationAllowableReuseDuration:` accepts a plain `f64`
        // (`NSTimeInterval`) on a newly created, unshared `LAContext`.
        #[allow(unsafe_code)]
        unsafe {
            context.setTouchIDAuthenticationAllowableReuseDuration(0.0);
        }

        let policy = LAPolicy::DeviceOwnerAuthentication;

        // Pre-flight policy availability check (e.g. account has no password set).
        // SAFETY: `canEvaluatePolicy_error` returns `Result<(), Retained<NSError>>`.
        let can_eval_res = {
            #[allow(unsafe_code)]
            unsafe {
                context.canEvaluatePolicy_error(policy)
            }
        };
        if let Err(err) = can_eval_res {
            let code = err.code();
            // SAFETY: Release resources of unused context immediately.
            #[allow(unsafe_code)]
            unsafe {
                context.invalidate();
            }
            return Err(map_can_evaluate_error(Some(code)));
        }

        let mac_ctx = Arc::new(MacContext { inner: context });
        let guard = registry.register(Arc::clone(&mac_ctx) as Arc<dyn Invalidatable>);
        let (responder, rx) = OnceResponder::pair();

        let reason = NSString::from_str(prompt);
        let reply_responder = Arc::clone(&responder);
        let reply_block = RcBlock::new(move |success: Bool, error: *mut NSError| {
            let error_code = if error.is_null() {
                None
            } else {
                // SAFETY: LocalAuthentication passes either NULL or a valid `NSError` pointer
                // valid for the duration of the reply callback.
                #[allow(unsafe_code)]
                let err_ref: &NSError = unsafe { &*error };
                Some(err_ref.code())
            };
            let outcome = map_eval_reply(success.as_bool(), error_code);
            let _ = reply_responder.complete(outcome);
        });

        // SAFETY: `evaluatePolicy_localizedReason_reply` copies `reply_block` onto an internal
        // Apple queue and returns immediately without blocking the calling thread. `mac_ctx` stays
        // retained by `guard` until either completion or cancellation/drop.
        #[allow(unsafe_code)]
        unsafe {
            mac_ctx
                .inner
                .evaluatePolicy_localizedReason_reply(policy, &reason, &reply_block);
        }

        Ok((guard, rx))
    }

    pub(super) async fn verify_macos(
        registry: Arc<ActiveContextRegistry>,
        prompt: String,
    ) -> PresenceOutcome {
        let (guard, rx) = match start_macos_evaluation(&registry, &prompt) {
            Ok(pair) => pair,
            Err(outcome) => return outcome,
        };
        let outcome = rx.await.unwrap_or(PresenceOutcome::Cancelled);
        guard.finish();
        outcome
    }
}

impl PresenceCheck for PlatformPresenceCheck {
    fn verify<'a>(&'a self, prompt: &'a str) -> PresenceFuture<'a> {
        #[cfg(target_os = "macos")]
        {
            let registry = Arc::clone(&self.registry);
            let owned_prompt = prompt.to_string();
            Box::pin(macos::verify_macos(registry, owned_prompt))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = prompt;
            Box::pin(async { PresenceOutcome::Unavailable })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct FakeContext {
        invalidations: AtomicUsize,
    }

    impl FakeContext {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                invalidations: AtomicUsize::new(0),
            })
        }

        fn count(&self) -> usize {
            self.invalidations.load(Ordering::SeqCst)
        }
    }

    impl Invalidatable for FakeContext {
        fn invalidate(&self) {
            self.invalidations.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn la_error_constants_match_apple_sdk_values() {
        use objc2_local_authentication::LAError;

        assert_eq!(
            LAError::AuthenticationFailed.0,
            LA_ERROR_AUTHENTICATION_FAILED
        );
        assert_eq!(LAError::UserCancel.0, LA_ERROR_USER_CANCEL);
        assert_eq!(LAError::UserFallback.0, LA_ERROR_USER_FALLBACK);
        assert_eq!(LAError::SystemCancel.0, LA_ERROR_SYSTEM_CANCEL);
        assert_eq!(LAError::PasscodeNotSet.0, LA_ERROR_PASSCODE_NOT_SET);
        assert_eq!(
            LAError::BiometryNotAvailable.0,
            LA_ERROR_BIOMETRY_NOT_AVAILABLE
        );
        assert_eq!(
            LAError::BiometryNotEnrolled.0,
            LA_ERROR_BIOMETRY_NOT_ENROLLED
        );
        assert_eq!(LAError::BiometryLockout.0, LA_ERROR_BIOMETRY_LOCKOUT);
        assert_eq!(LAError::AppCancel.0, LA_ERROR_APP_CANCEL);
        assert_eq!(LAError::InvalidContext.0, LA_ERROR_INVALID_CONTEXT);
        assert_eq!(LAError::NotInteractive.0, LA_ERROR_NOT_INTERACTIVE);
    }

    #[test]
    fn la_error_code_mapping_covers_cancel_and_unavailable() {
        for cancel_code in [
            LA_ERROR_AUTHENTICATION_FAILED,
            LA_ERROR_USER_CANCEL,
            LA_ERROR_USER_FALLBACK,
            LA_ERROR_SYSTEM_CANCEL,
            LA_ERROR_APP_CANCEL,
            LA_ERROR_INVALID_CONTEXT,
        ] {
            assert_eq!(
                map_la_error_code(cancel_code),
                PresenceOutcome::Cancelled,
                "expected Cancelled for LAError code {cancel_code}"
            );
        }

        for unavailable_code in [
            LA_ERROR_PASSCODE_NOT_SET,
            LA_ERROR_BIOMETRY_NOT_AVAILABLE,
            LA_ERROR_BIOMETRY_NOT_ENROLLED,
            LA_ERROR_BIOMETRY_LOCKOUT,
            LA_ERROR_NOT_INTERACTIVE,
            -9999,
        ] {
            assert_eq!(
                map_la_error_code(unavailable_code),
                PresenceOutcome::Unavailable,
                "expected Unavailable for LAError code {unavailable_code}"
            );
        }
    }

    #[test]
    fn eval_reply_and_can_evaluate_mapping_are_strict() {
        assert_eq!(map_eval_reply(true, None), PresenceOutcome::Verified);
        assert_eq!(
            map_eval_reply(false, Some(LA_ERROR_USER_CANCEL)),
            PresenceOutcome::Cancelled
        );
        assert_eq!(
            map_eval_reply(false, Some(LA_ERROR_PASSCODE_NOT_SET)),
            PresenceOutcome::Unavailable
        );
        assert_eq!(map_eval_reply(false, None), PresenceOutcome::Cancelled);

        assert_eq!(
            map_can_evaluate_error(Some(LA_ERROR_PASSCODE_NOT_SET)),
            PresenceOutcome::Unavailable
        );
        assert_eq!(
            map_can_evaluate_error(Some(LA_ERROR_NOT_INTERACTIVE)),
            PresenceOutcome::Unavailable
        );
        assert_eq!(map_can_evaluate_error(None), PresenceOutcome::Unavailable);
    }

    #[tokio::test]
    async fn once_responder_completes_only_once() {
        let (responder, rx) = OnceResponder::pair();
        assert!(responder.complete(PresenceOutcome::Verified));
        assert!(!responder.complete(PresenceOutcome::Cancelled));
        assert!(!responder.complete(PresenceOutcome::Unavailable));
        assert_eq!(rx.await.unwrap(), PresenceOutcome::Verified);
    }

    #[test]
    fn dropping_pending_guard_invalidates_context_and_unregisters() {
        let registry = Arc::new(ActiveContextRegistry::default());
        let ctx = FakeContext::new();
        {
            let _guard = registry.register(Arc::clone(&ctx) as Arc<dyn Invalidatable>);
            assert_eq!(registry.active_count(), 1);
            assert_eq!(ctx.count(), 0);
        }
        assert_eq!(registry.active_count(), 0);
        assert_eq!(ctx.count(), 1);
    }

    #[test]
    fn invalidate_all_invalidates_all_inflight_contexts() {
        let registry = Arc::new(ActiveContextRegistry::default());
        let ctx1 = FakeContext::new();
        let ctx2 = FakeContext::new();
        let guard1 = registry.register(Arc::clone(&ctx1) as Arc<dyn Invalidatable>);
        let guard2 = registry.register(Arc::clone(&ctx2) as Arc<dyn Invalidatable>);
        assert_eq!(registry.active_count(), 2);

        registry.invalidate_all();
        assert_eq!(registry.active_count(), 0);
        assert_eq!(ctx1.count(), 1);
        assert_eq!(ctx2.count(), 1);

        // Guard drop still invokes invalidate on its held reference safely (idempotent in ObjC).
        drop(guard1);
        drop(guard2);
        assert_eq!(registry.active_count(), 0);
    }

    #[test]
    fn normal_finish_invalidates_once_and_does_not_double_invalidate_on_drop() {
        let registry = Arc::new(ActiveContextRegistry::default());
        let ctx = FakeContext::new();
        let guard = registry.register(Arc::clone(&ctx) as Arc<dyn Invalidatable>);
        guard.finish();
        assert_eq!(registry.active_count(), 0);
        assert_eq!(ctx.count(), 1);
    }
}
