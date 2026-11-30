use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
    rc::Retained,
    runtime::{AnyClass, ProtocolObject},
    sel,
};
use objc2_foundation::{
    NSArray, NSObject, NSObjectNSDelayedPerforming, NSObjectProtocol, NSRunLoop,
    NSRunLoopCommonModes,
};
use objc2_quartz_core::{
    CAMetalDisplayLink, CAMetalDisplayLinkDelegate, CAMetalDisplayLinkUpdate, CAMetalLayer,
};
use std::cell::{Cell, RefCell};

thread_local! {
    // QuartzCore dispatches multiple windows' links in one pass. Closing another
    // window from an update is just as unsafe as invalidating the current link.
    static UPDATE_DEPTH: Cell<usize> = const { Cell::new(0) };
    static RETIRED_LINKS: RefCell<Vec<Retained<CAMetalDisplayLink>>> = const { RefCell::new(Vec::new()) };
    static PARKED_WORK: RefCell<Vec<Retained<DeferredMetalWork>>> = const { RefCell::new(Vec::new()) };
}

struct MetalUpdateGuard;

impl MetalUpdateGuard {
    fn enter() -> Self {
        UPDATE_DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self
    }
}

impl Drop for MetalUpdateGuard {
    fn drop(&mut self) {
        let outermost = UPDATE_DEPTH.with(|depth| {
            depth.set(depth.get() - 1);
            depth.get() == 0
        });
        if outermost {
            let parked = PARKED_WORK.with(|work| std::mem::take(&mut *work.borrow_mut()));
            for work in parked {
                // QuartzCore is still on the stack here. Only schedule a new
                // native turn; never invalidate links or run callbacks in Drop.
                work.schedule();
            }
        }
    }
}

/// Whether this thread is inside any Metal display-link delegate update.
pub fn metal_update_in_progress() -> bool {
    UPDATE_DEPTH.with(|depth| depth.get() != 0)
}

/// Whether layer drawing/restarting must wait for native dispatch and retirement.
/// AppKit can request a draw after a delegate returns but before our timer runs.
pub fn metal_layer_work_requires_deferral() -> bool {
    metal_update_in_progress() || RETIRED_LINKS.with(|links| !links.borrow().is_empty())
}

struct DeferredMetalWorkIvars {
    callback: RefCell<Option<Box<dyn FnOnce()>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements. All scheduling and
    // callbacks stay on the main run loop, enforced by MainThreadOnly.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DeferredMetalWorkIvars]
    struct DeferredMetalWork;

    unsafe impl NSObjectProtocol for DeferredMetalWork {}

    impl DeferredMetalWork {
        #[unsafe(method(runDeferredMetalWork:))]
        fn run(&self, _object: Option<&NSObject>) {
            #[cfg(any(test, feature = "test-support"))]
            test_support::record(|observation| observation.deferred_work_attempts += 1);
            // A modal/nested event loop can run a timer before the outer Metal
            // callback returns. Park until that scope exits: reposting a zero-
            // delay timer here would busy-poll for the whole nested event loop.
            if metal_update_in_progress() {
                PARKED_WORK.with(|work| work.borrow_mut().push(self.retain()));
                return;
            }
            // A synchronous draw may have been queued before a later callback
            // retired its layer's link. Drain all retirements before any work,
            // independently of the order AppKit fires the scheduled timers.
            let retired = RETIRED_LINKS.with(|links| std::mem::take(&mut *links.borrow_mut()));
            for link in retired {
                invalidate(&link);
                #[cfg(any(test, feature = "test-support"))]
                test_support::record(|observation| observation.pending_invalidations -= 1);
            }
            let callback = self.ivars().callback.borrow_mut().take();
            if let Some(callback) = callback {
                callback();
            }
        }
    }
);

impl DeferredMetalWork {
    fn schedule(&self) {
        // Unlike GPUI effect deferral, this returns to the native run loop.
        // Common modes also drain work during AppKit event tracking. The timer
        // retains the work and closure; RETIRED_LINKS separately owns the links.
        unsafe {
            self.performSelector_withObject_afterDelay_inModes(
                sel!(runDeferredMetalWork:),
                None,
                0.0,
                &NSArray::from_slice(&[NSRunLoopCommonModes]),
            );
        }
    }
}

/// Run work on a later native run-loop turn outside all Metal update callbacks.
///
/// Use this for synchronous layer operations that must follow a retired link's
/// invalidation. Merely pausing a link does not permit `nextDrawable` on its layer.
pub fn defer_after_metal_update(main_thread: MainThreadMarker, callback: impl FnOnce() + 'static) {
    let work = DeferredMetalWork::alloc(main_thread).set_ivars(DeferredMetalWorkIvars {
        callback: RefCell::new(Some(Box::new(callback))),
    });
    // SAFETY: NSObject's init is its designated initializer.
    let work: Retained<DeferredMetalWork> = unsafe { msg_send![super(work), init] };
    work.schedule();
}

struct MetalDisplayLinkDelegateIvars {
    callback: Box<dyn Fn(&CAMetalDisplayLinkUpdate)>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = MetalDisplayLinkDelegateIvars]
    struct MetalDisplayLinkDelegate;

    unsafe impl NSObjectProtocol for MetalDisplayLinkDelegate {}

    unsafe impl CAMetalDisplayLinkDelegate for MetalDisplayLinkDelegate {
        #[unsafe(method(metalDisplayLink:needsUpdate:))]
        fn needs_update(&self, _link: &CAMetalDisplayLink, update: &CAMetalDisplayLinkUpdate) {
            // The callback may destroy its frame source, releasing our owner's
            // retain. Keep the update scope through the delegate's final release:
            // destroying captured values may retire other links as well.
            let _update = MetalUpdateGuard::enter();
            let delegate = self.retain();
            #[cfg(any(test, feature = "test-support"))]
            test_support::record(|observation| observation.callbacks += 1);
            (delegate.ivars().callback)(update);
        }
    }
);

impl MetalDisplayLinkDelegate {
    fn new(
        main_thread: MainThreadMarker,
        callback: impl Fn(&CAMetalDisplayLinkUpdate) + 'static,
    ) -> Retained<Self> {
        let this = Self::alloc(main_thread).set_ivars(MetalDisplayLinkDelegateIvars {
            callback: Box::new(callback),
        });
        // SAFETY: `NSObject`'s `init` is its designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// A main-run-loop source of Metal drawables on macOS 14+ and iOS/iPadOS 17+.
///
/// Callbacks run on the run loop the link is registered with:
/// <https://developer.apple.com/documentation/quartzcore/cametaldisplaylink>.
/// This wrapper uses the main run loop because GPUI renders on the foreground thread.
pub struct MetalFrameSource {
    link: Retained<CAMetalDisplayLink>,
    // The link holds its delegate weakly.
    _delegate: Retained<MetalDisplayLinkDelegate>,
    _main_thread: MainThreadMarker,
}

impl MetalFrameSource {
    /// Whether this system has `CAMetalDisplayLink` (macOS 14+, iOS/iPadOS 17+).
    pub fn is_available() -> bool {
        AnyClass::get(c"CAMetalDisplayLink").is_some()
    }

    /// Starts delivering updates for `layer`, or returns `None` where
    /// `CAMetalDisplayLink` is unavailable.
    pub fn new(
        layer: &CAMetalLayer,
        main_thread: MainThreadMarker,
        callback: impl Fn(&CAMetalDisplayLinkUpdate) + 'static,
    ) -> Option<Self> {
        if !Self::is_available() {
            return None;
        }
        let delegate = MetalDisplayLinkDelegate::new(main_thread, callback);
        let link = CAMetalDisplayLink::initWithMetalLayer(CAMetalDisplayLink::alloc(), layer);
        link.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        // The default range follows the display and system power policy:
        // https://developer.apple.com/documentation/quartzcore/cametaldisplaylink/preferredframeraterange
        // SAFETY: the retained marker confines the source to the main thread,
        // and the main run loop outlives the source.
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        #[cfg(any(test, feature = "test-support"))]
        test_support::record(|observation| observation.created += 1);
        Some(Self {
            link,
            _delegate: delegate,
            _main_thread: main_thread,
        })
    }

    /// A paused link delivers no updates and acquires no drawables.
    pub fn set_paused(&self, paused: bool) {
        self.link.setPaused(paused);
    }

    pub fn is_paused(&self) -> bool {
        self.link.isPaused()
    }
}

impl Drop for MetalFrameSource {
    fn drop(&mut self) {
        if !metal_update_in_progress() {
            invalidate(&self.link);
            return;
        }
        // invalidate() clears QuartzCore's MetalLinkItem while dispatch_items
        // still uses it after our delegate returns (NyaTerm #1252). Retaining
        // only the delegate or layer does not protect that internal item.
        self.link.setPaused(true);
        self.link.setDelegate(None);
        RETIRED_LINKS.with(|links| links.borrow_mut().push(self.link.clone()));
        #[cfg(any(test, feature = "test-support"))]
        test_support::record(|observation| {
            observation.pending_invalidations += 1;
            observation.deferred_invalidations += 1;
        });
        defer_after_metal_update(self._main_thread, || {});
    }
}

fn invalidate(link: &CAMetalDisplayLink) {
    #[cfg(any(test, feature = "test-support"))]
    test_support::record(|observation| {
        observation.invalidated += 1;
        observation.invalidated_during_update += usize::from(metal_update_in_progress());
    });
    link.invalidate();
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::{MetalUpdateGuard, PARKED_WORK};
    use objc2::MainThreadMarker;
    use std::cell::Cell;

    /// Content-free observations of real native source creation and callbacks.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Observation {
        pub created: usize,
        pub callbacks: usize,
        pub invalidated: usize,
        pub invalidated_during_update: usize,
        pub deferred_invalidations: usize,
        pub pending_invalidations: usize,
        pub deferred_work_attempts: usize,
    }

    thread_local! {
        static OBSERVATION: Cell<Observation> = Cell::new(Observation::default());
    }

    pub fn observation() -> Observation {
        OBSERVATION.get()
    }

    /// Exercise nested native run loops under the production update guard,
    /// without depending on a GPU delivering another display-link update.
    pub fn with_simulated_update<R>(
        _main_thread: MainThreadMarker,
        callback: impl FnOnce() -> R,
    ) -> R {
        let _update = MetalUpdateGuard::enter();
        callback()
    }

    pub fn parked_work_count() -> usize {
        PARKED_WORK.with(|work| work.borrow().len())
    }

    pub(super) fn record(update: impl FnOnce(&mut Observation)) {
        let mut observation = OBSERVATION.get();
        update(&mut observation);
        OBSERVATION.set(observation);
    }
}

#[cfg(test)]
mod tests {
    use super::{MetalUpdateGuard, metal_update_in_progress};

    #[test]
    fn nested_updates_and_unwinding_restore_the_dispatch_depth() {
        assert!(!metal_update_in_progress());
        let outer = MetalUpdateGuard::enter();
        assert!(metal_update_in_progress());
        let result = std::panic::catch_unwind(|| {
            let _inner = MetalUpdateGuard::enter();
            panic!("exercise unwinding outside the Objective-C boundary");
        });
        assert!(result.is_err());
        assert!(metal_update_in_progress());
        drop(outer);
        assert!(!metal_update_in_progress());
    }
}
