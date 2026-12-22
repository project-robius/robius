//! Our delegate methods, added to the app's delegate classes at runtime. The OS passes URLs only
//! to the app's (or scene's) delegate, and a toolkit's own delegate (Makepad's, say) doesn't pass
//! them on. Where a class already has one of these methods, ours replaces it and calls it too,
//! and where the delegate forwarded such calls to another object (as SwiftUI's does), ours
//! forwards them there, so the app still gets every call.

use std::{ffi::CStr, ptr, sync::Mutex};

use objc2::{
    ffi, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Imp, Sel},
};

use crate::lock;

/// One of our methods.
pub(super) struct Method {
    pub(super) selector: Sel,
    pub(super) imp: Imp,
    /// Its type encoding, for a class that doesn't have the method yet.
    pub(super) types: &'static CStr,
}

/// A selector of ours on a class we hooked, and what ran for it there before.
struct Hooked {
    class: &'static AnyClass,
    selector: Sel,
    /// The class's own method, which ours replaced, or the one it inherited, which ours overrides.
    previous: Option<Imp>,
}

static HOOKED: Mutex<Vec<Hooked>> = Mutex::new(Vec::new());

/// Puts `methods` on `delegate`'s class, once per class. Returns whether it added any.
pub(super) fn hook_object(delegate: &AnyObject, methods: &[Method]) -> bool {
    // `class` rather than the object's runtime class, which is KVO's own subclass while KVO
    // observes the delegate, and goes back once it stops.
    // SAFETY: `class` takes nothing and returns the object's class.
    let class: &'static AnyClass = unsafe { msg_send![delegate, class] };
    hook_class(class, methods)
}

/// Puts `methods` on `class`, unless it already has them, its own or through its superclass.
/// Returns whether it added any.
pub(super) fn hook_class(class: &'static AnyClass, methods: &[Method]) -> bool {
    let mut is_changed = false;
    let mut hooked = lock(&HOOKED);
    for method in methods {
        let is_hooked = hooked
            .iter()
            .any(|entry| ptr::eq(entry.class, class) && entry.selector == method.selector);
        if is_hooked {
            continue;
        }
        let current = get_implementation(class, method.selector);
        // A subclass of a class we hooked already runs ours, which mustn't run twice.
        if current.is_some_and(|imp| imp as usize == method.imp as usize) {
            continue;
        }
        let class_ptr = ptr::from_ref(class).cast_mut();
        // SAFETY: the caller's methods have the signatures their selectors have on a delegate,
        // and `types` is their encoding.
        unsafe {
            ffi::class_replaceMethod(
                class_ptr,
                method.selector,
                method.imp,
                method.types.as_ptr(),
            )
        };
        hooked.push(Hooked {
            class,
            selector: method.selector,
            previous: current,
        });
        is_changed = true;
    }
    is_changed
}

/// The method `class` runs for `selector`, its own or an inherited one.
fn get_implementation(class: &AnyClass, selector: Sel) -> Option<Imp> {
    let class = ptr::from_ref(class).cast_mut();
    // SAFETY: `class` is a class, and the selector is a selector.
    let method = unsafe { ffi::class_getInstanceMethod(class, selector) };
    if method.is_null() {
        return None;
    }
    // SAFETY: `method` is the class's method.
    unsafe { ffi::method_getImplementation(method) }
}

/// Where a call that one of our methods took still goes.
pub(super) enum Next {
    /// The method ours replaced or overrode, for the same object.
    Previous(Imp),
    /// The object the delegate forwards the call to.
    Target(Retained<AnyObject>),
}

impl Next {
    /// The receiver and implementation to call, given the delegate the call came to.
    pub(super) fn call_parts(&self, this: *mut AnyObject) -> (*mut AnyObject, Imp) {
        match self {
            Self::Previous(imp) => (this, *imp),
            // SAFETY: `objc_msgSend` is called with the signature of the method it sends.
            Self::Target(target) => (Retained::as_ptr(target).cast_mut(), ffi::objc_msgSend),
        }
    }
}

/// Where the call of `cmd`, made to delegate `this`, goes besides ours.
///
/// # Safety
/// `this` must be the object the call came to.
pub(super) unsafe fn find_next(this: *mut AnyObject, cmd: Sel) -> Option<Next> {
    // SAFETY: the caller passes the object the call came to.
    let this = unsafe { this.as_ref() }?;
    // SAFETY: `class` takes nothing and returns the object's class.
    let mut class: Option<&AnyClass> = Some(unsafe { msg_send![this, class] });
    let hooked_class = loop {
        let current = class?;
        let found = lock(&HOOKED)
            .iter()
            .find(|entry| ptr::eq(entry.class, current) && entry.selector == cmd)
            .map(|entry| (entry.class, entry.previous));
        if let Some(found) = found {
            break found;
        }
        class = current.superclass();
    };
    if let (_, Some(previous)) = hooked_class {
        return Some(Next::Previous(previous));
    }
    // A delegate that forwards what it doesn't implement, like SwiftUI's, forwarded these calls
    // until ours took them.
    // SAFETY: NSObject's method, which takes a selector and returns an object or nil.
    let target: Option<Retained<AnyObject>> =
        unsafe { msg_send![this, forwardingTargetForSelector: cmd] };
    let target = target?;
    // Not back to a delegate with our methods, which would pass the call on again.
    let is_elsewhere = !ptr::eq(&*target, this)
        && responds_to(&target, cmd)
        && !is_kind_of(&target, hooked_class.0);
    is_elsewhere.then_some(Next::Target(target))
}

pub(super) fn responds_to(object: &AnyObject, selector: Sel) -> bool {
    // SAFETY: NSObject's method, which takes a selector and returns a BOOL.
    unsafe { msg_send![object, respondsToSelector: selector] }
}

fn is_kind_of(object: &AnyObject, class: &AnyClass) -> bool {
    // SAFETY: NSObject's method, which takes a class and returns a BOOL.
    unsafe { msg_send![object, isKindOfClass: class] }
}
