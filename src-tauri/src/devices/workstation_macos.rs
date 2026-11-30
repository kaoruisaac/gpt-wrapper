use block2::RcBlock;
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceDidWakeNotification, NSWorkspaceSessionDidBecomeActiveNotification,
    NSWorkspaceSessionDidResignActiveNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::NSNotification;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};

static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);
static AWAKE: AtomicBool = AtomicBool::new(false);
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

pub fn ready() -> bool {
    SESSION_ACTIVE.load(Ordering::SeqCst) && AWAKE.load(Ordering::SeqCst)
}

pub fn start(stop: Arc<AtomicBool>) {
    // Call during Tauri setup on the main thread. AppKit posts an initial
    // resign notification when an app starts in an inactive login session.
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    SESSION_ACTIVE.store(true, Ordering::SeqCst);
    AWAKE.store(true, Ordering::SeqCst);
    unsafe {
        for (name, state, value) in [
            (NSWorkspaceWillSleepNotification, &AWAKE, false),
            (NSWorkspaceDidWakeNotification, &AWAKE, true),
            (
                NSWorkspaceSessionDidResignActiveNotification,
                &SESSION_ACTIVE,
                false,
            ),
            (
                NSWorkspaceSessionDidBecomeActiveNotification,
                &SESSION_ACTIVE,
                true,
            ),
        ] {
            let stop = stop.clone();
            let callback = RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| {
                if !stop.load(Ordering::SeqCst) {
                    state.store(false, Ordering::SeqCst);
                    GENERATION.fetch_add(1, Ordering::SeqCst);
                    state.store(value, Ordering::SeqCst);
                }
            });
            // NSWorkspace owns the observers for the life of this app.
            center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &callback);
        }
    }
}
