//! Edit menu validation and dispatch on a focused `TextArea` whose editing
//! shortcuts are bound with `When::Always` (as `RichEditor`'s hidden keyboard
//! sink binds `cmd+c`, `cmd+x` and `cmd+a`).
//!
//! `NSH_INPUT_EDIT_MENU_CHECK_ONLY=1` runs this check alone.

use std::{
    sync::{
        Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use nsh_base::input;
use nsh_core::{keymap::When, prelude::*};
use nsh_platform_macos::{
    self as platform,
    objc2::{
        MainThreadMarker, MainThreadOnly, Message, msg_send, rc::Retained, runtime::Bool, sel,
    },
    objc2_app_kit::{
        NSAccessibility, NSApplication, NSBackingStoreType, NSEventMask, NSMenuItem, NSTextView,
        NSView, NSWindow, NSWindowStyleMask,
    },
    objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRange, NSRect, NSSize, NSString},
};

/// 0: consuming bindings (selection present); 1: pass-through copy/cut (empty
/// selection); 2: no `When::Always` bindings (plain input).
static MODE: AtomicU8 = AtomicU8::new(0);
static FIRED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

fn record(name: &'static str) {
    FIRED.lock().unwrap().push(name);
}

fn fired() -> Vec<&'static str> {
    FIRED.lock().unwrap().clone()
}

#[component]
fn Page() -> impl IntoElement {
    let mode = signal(MODE.load(Ordering::SeqCst));
    set_interval(Duration::from_millis(5), move || {
        let now = MODE.load(Ordering::SeqCst);
        if mode.get_untracked() != now {
            mode.set(now);
        }
    });
    effect(move || {
        let current = mode.get();
        if current == 2 {
            return;
        }
        let pass = current == 1;
        for (keys, name, pass_through) in [
            ("mod+c", "copy", pass),
            ("mod+x", "cut", pass),
            ("mod+a", "selectAll", false),
        ] {
            on_key_with(
                keys,
                KeyOptions {
                    when: When::Always,
                    for_focus: true,
                    pass_through,
                    ..Default::default()
                },
                move |_| record(name),
            );
        }
    });
    view().size_full().p(px(16.0)).child(
        input()
            .test_id("sink")
            .multiline(true)
            .value("hello")
            .w(px(200.0))
            .h(px(60.0)),
    )
}

fn find(view: &NSView, id: &str) -> Option<Retained<NSView>> {
    if view
        .accessibilityIdentifier()
        .is_some_and(|v| v.to_string() == id)
    {
        return Some(view.retain());
    }
    view.subviews().iter().find_map(|v| find(&v, id))
}

fn text_area(root: &NSView) -> Option<Retained<NSTextView>> {
    fn first(view: &NSView) -> Option<Retained<NSTextView>> {
        view.subviews()
            .iter()
            .find_map(|child| match child.downcast_ref::<NSTextView>() {
                Some(tv) => Some(tv.retain()),
                None => first(&child),
            })
    }
    first(&*find(root, "sink")?)
}

fn pump(app: &NSApplication, ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    // SAFETY: AppKit's immutable default run-loop mode.
    let mode = unsafe { NSDefaultRunLoopMode };
    while Instant::now() < deadline {
        if let Some(e) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(&NSDate::dateWithTimeIntervalSinceNow(0.002)),
            mode,
            true,
        ) {
            app.sendEvent(&e);
        }
        app.updateWindows();
    }
}

fn until(app: &NSApplication, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        pump(app, 10);
    }
}

fn validates(mtm: MainThreadMarker, responder: &NSTextView, action: objc2::runtime::Sel) -> bool {
    // SAFETY: constructing an NSMenuItem with a valid standard action selector.
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str("Action"),
            Some(action),
            &NSString::from_str(""),
        )
    };
    // SAFETY: NSTextView implements validateUserInterfaceItem:.
    let ok: Bool = unsafe { msg_send![responder, validateUserInterfaceItem: &*item] };
    ok.as_bool()
}

pub(super) fn run() {
    let mtm = MainThreadMarker::new().unwrap();
    let app = NSApplication::sharedApplication(mtm);
    app.finishLaunching();
    // SAFETY: window creation and ownership on the main thread.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(200.0, 200.0), NSSize::new(300.0, 140.0)),
            NSWindowStyleMask::Titled,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // SAFETY: retained here through close.
    unsafe { window.setReleasedWhenClosed(false) };
    let surface = platform::AppView::new(
        mtm,
        platform::AppOptions {
            size: (300, 140),
            ..Default::default()
        },
    );
    let root = surface.view();
    window.setContentView(Some(&root));
    MODE.store(0, Ordering::SeqCst);
    FIRED.lock().unwrap().clear();
    surface.load(platform::App::Rust(platform::Root::of::<Page>()));
    until(&app, "the text area did not mount", || {
        text_area(&root).is_some()
    });

    let tv = text_area(&root).unwrap();
    assert!(window.makeFirstResponder(Some(&tv)));
    tv.setSelectedRange(NSRange::new(0, 0));
    pump(&app, 40);

    // Mode 0: consuming bindings enable Copy, Cut and Select All even when the
    // underlying NSTextView selection is empty, and dispatch to the bindings.
    assert!(
        validates(mtm, &tv, sel!(copy:)),
        "Copy should be enabled when a consuming mod+c binding is active"
    );
    assert!(
        validates(mtm, &tv, sel!(cut:)),
        "Cut should be enabled when a consuming mod+x binding is active"
    );
    assert!(
        validates(mtm, &tv, sel!(selectAll:)),
        "Select All should be enabled when a consuming mod+a binding is active"
    );
    for action in [sel!(copy:), sel!(cut:), sel!(selectAll:)] {
        // SAFETY: standard edit action selectors accept a nil sender.
        assert!(unsafe { tv.tryToPerform_with(action, None) });
    }
    until(
        &app,
        "Edit menu actions did not fire keymap bindings",
        || fired() == ["copy", "cut", "selectAll"],
    );

    // Mode 1: pass-through copy/cut (empty RichEditor selection) leaves Copy
    // and Cut disabled while Select All remains enabled.
    MODE.store(1, Ordering::SeqCst);
    until(&app, "pass-through copy did not disable Copy", || {
        !validates(mtm, &tv, sel!(copy:))
    });
    assert!(
        !validates(mtm, &tv, sel!(cut:)),
        "Cut should be disabled when mod+x passes through"
    );
    assert!(
        validates(mtm, &tv, sel!(selectAll:)),
        "Select All should remain enabled"
    );

    // Mode 2: plain input without When::Always bindings keeps NSTextView's own
    // validation (disabled when empty, enabled with a native selection).
    MODE.store(2, Ordering::SeqCst);
    pump(&app, 40);
    assert!(!validates(mtm, &tv, sel!(copy:)));
    assert!(!validates(mtm, &tv, sel!(cut:)));
    tv.setSelectedRange(NSRange::new(0, 3));
    assert!(validates(mtm, &tv, sel!(copy:)));
    assert!(validates(mtm, &tv, sel!(cut:)));

    window.close();
}
