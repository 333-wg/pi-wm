//! Full native macOS backend for Pi-Dive — complete Freefall macOS parity in pure Rust C-ABI
//! (CoreFoundation, CoreGraphics, ApplicationServices/AX, Carbon TIS/UCKeyTranslate, Darwin sysctl;
//! zero Swift or Python runtime required):
//!
//! - **Real Process Identity (`ProcessIdentity+Darwin.swift`)**: Darwin `sysctl` (`CTL_KERN`,
//!   `KERN_PROC`, `KERN_PROC_PID`) reads kernel `kp_proc.p_starttime` (`tv_sec`, `tv_usec`) so
//!   PID reuse can never hijack a bound Private-mode target.
//! - **Screen Capture & Privacy (`Capture.swift`, `FrameGate.swift`, `SecureFieldMask.swift`)**:
//!   Dynamic `CGWindowListCreateImage` lookup with automatic `/usr/sbin/screencapture` fallback
//!   for macOS 15+, dense 256×160 `FrameGate` luma diff (`changed`, `changed_rect`, `windows_count`),
//!   `frame_gate::fit()` aspect-preserving resize, Private fail-closed single-app masking,
//!   password-manager window blackout, and live `AXSecureTextField` / `AXWebArea` bounds blackout.
//! - **Accessibility Engine (`AX.swift`, `Elements.swift`, `Executor.swift`)**:
//!   `AXUIElementSetMessagingTimeout(0.2)`, `AXManualAccessibility = true` for Chromium/Electron apps,
//!   `AXUIElementCopyElementAtPosition` + `element_or_deepest` refinement, live retained element
//!   table with `mac_core::element_changed` drift check, `ax_click` (4-level parent climb),
//!   `ax_type` (`AXSelectedText` + 200ms poll + `mac_core::did_ax_insert`, fallback `AXValue` via
//!   `mac_core::next_ax_value`), verified `Cmd+A` `select_all` + `replace_selection`, and `ax_press`
//!   (`AXConfirm` / `AXCancel`).
//! - **Event Posting (`EventPoster.swift`, `KeyboardLayout.swift`)**:
//!   Private `CGEventSource` (`userData = EVENT_TAG`, `localEventsSuppressionInterval = 0`),
//!   `CGEventPostToPid` with `kCGMouseEventWindowUnderMousePointer` (91/92) routing,
//!   line-unit scroll wheel (`kCGScrollEventUnitLine = 1`, `scroll_lines`, explicit `CGEventSetLocation`),
//!   Carbon `TIS` + `UCKeyTranslate` layout resolution (for AZERTY/ISO/non-Latin IMEs),
//!   `mac_core::refused_chord` (Lock/Logout/Force Quit/app-only shortcuts), `Held::let_go_events()`,
//!   Private Drive `check_click_stack` occlusion guard & `AXFrontmost` verification.
//! - **Global Input Monitor (`InputTap.swift`)**:
//!   Listen-only `CGEventTap` with automatic re-enable on `kCGEventTapDisabledByTimeout` /
//!   `kCGEventTapDisabledByUserInput` and `CGEventTapIsEnabled` verification.
//! - **App / Folder / URL Opening & Clipboard (`Executor.swift`, `ApplicationNames.swift`)**:
//!   `/Applications`, `/System/Applications`, `~/Applications`, localized `Info.plist` names,
//!   folders in Finder, Private-mode restriction, `copy X Y W H` PNG clipboard write, and
//!   `focus_last_external_window()` via `AXFrontmost`.

#![allow(non_camel_case_types, non_upper_case_globals, dead_code)]

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::commands::Command;
use crate::elements::{ElementSnapshot, ElementTable};
use crate::frame_gate::{
    self, Bgra, Button, FrameGate, Held, Mapping, PlannedEvent, MAX_EDGE,
};
use crate::keys::macos_keycode;
use crate::mac_core::{
    self, StackedWindow, CG_EVENT_TAP_DISABLED_BY_TIMEOUT,
    CG_EVENT_TAP_DISABLED_BY_USER_INPUT, CG_MOUSE_WINDOW_THAT_CAN_HANDLE,
    CG_MOUSE_WINDOW_UNDER_POINTER,
};
use crate::platform::{
    CapturedFrame, DesktopBackend, OverlaySnapshot, PermissionStatus, PlatformDiagnostics,
};
use crate::privacy::{
    black_out, mask_outside, plan_capture, CaptureScope, TargetBinding, WindowInfo,
};
use crate::protocol::{AxElement, DisplayInfo, Mode, Platform, Point};
use crate::safety::{UserEvent, UserEventKind, EVENT_TAG};

// ---------------------------------------------------------------------------
// CoreFoundation / CoreGraphics / ApplicationServices / Carbon C-ABI bindings
// ---------------------------------------------------------------------------

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFNumberRef = *const c_void;
type CFDataRef = *const c_void;
type CFRunLoopRef = *const c_void;
type CFRunLoopSourceRef = *const c_void;
type CFMachPortRef = *const c_void;
type CGDirectDisplayID = u32;
type CGWindowID = u32;
type CGImageRef = *const c_void;
type CGColorSpaceRef = *const c_void;
type CGContextRef = *const c_void;
type CGEventRef = *mut c_void;
type CGEventSourceRef = *const c_void;
type CGEventTapProxy = *const c_void;
type AXUIElementRef = *const c_void;
type AXValueRef = *const c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CFRange {
    location: isize,
    length: isize,
}

const kCFStringEncodingUTF8: u32 = 0x0800_0100;
const kCFNumberSInt32Type: i32 = 3;
const kCFNumberFloat64Type: i32 = 13;
const kCGWindowListOptionOnScreenOnly: u32 = 1 << 0;
const kCGWindowListExcludeDesktopElements: u32 = 1 << 4;
const kCGWindowImageDefault: u32 = 0;
const kCGNullWindowID: u32 = 0;
const kCGImageAlphaPremultipliedFirst: u32 = 2;
const kCGBitmapByteOrder32Little: u32 = 2 << 12;

// CGEventSource states
const kCGEventSourceStatePrivate: i32 = -1;

// CGEvent types
const kCGEventLeftMouseDown: u32 = 1;
const kCGEventLeftMouseUp: u32 = 2;
const kCGEventRightMouseDown: u32 = 3;
const kCGEventRightMouseUp: u32 = 4;
const kCGEventMouseMoved: u32 = 5;
const kCGEventLeftMouseDragged: u32 = 6;
const kCGEventRightMouseDragged: u32 = 7;
const kCGEventKeyDown: u32 = 10;
const kCGEventKeyUp: u32 = 11;
const kCGEventFlagsChanged: u32 = 12;
const kCGEventScrollWheel: u32 = 22;
const kCGEventOtherMouseDown: u32 = 25;
const kCGEventOtherMouseUp: u32 = 26;
const kCGEventOtherMouseDragged: u32 = 27;

const kCGMouseButtonLeft: u32 = 0;
const kCGMouseButtonRight: u32 = 1;
const kCGMouseButtonCenter: u32 = 2;
const kCGScrollEventUnitLine: u32 = 1;
const kCGHIDEventTap: u32 = 0;
const kCGSessionEventTap: u32 = 1;
const kCGHeadInsertEventTap: u32 = 0;
const kCGEventTapOptionListenOnly: u32 = 1;
const kCGEventSourceUserData: u32 = 42;
const kCGKeyboardEventKeycode: u32 = 9;
const kCGMouseEventClickState: u32 = 1;

const kCGEventFlagMaskShift: u64 = 1 << 17;
const kCGEventFlagMaskControl: u64 = 1 << 18;
const kCGEventFlagMaskAlternate: u64 = 1 << 19;
const kCGEventFlagMaskCommand: u64 = 1 << 20;

const kAXValueCGPointType: u32 = 1;
const kAXValueCGSizeType: u32 = 2;
const kAXValueCFRangeType: u32 = 4;

const kUCKeyActionDown: u16 = 0;
const kUCKeyTranslateNoDeadKeysMask: u32 = 1;

const AX_MESSAGING_TIMEOUT_S: f32 = 0.2;
const AX_SECURE_TIMEOUT_S: f32 = 0.08;
const AX_TYPE_SETTLE_MS: u64 = 200;

const PRESS_ROLES: &[&str] = &[
    "AXButton",
    "AXCheckBox",
    "AXRadioButton",
    "AXMenuItem",
    "AXMenuButton",
    "AXPopUpButton",
    "AXLink",
    "AXDisclosureTriangle",
    "AXTab",
    "AXCell",
];

const TEXT_ROLES: &[&str] = &[
    "AXTextField",
    "AXTextArea",
    "AXSearchField",
    "AXComboBox",
    "AXSecureTextField",
];

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFEqual(cf1: CFTypeRef, cf2: CFTypeRef) -> bool;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    static kCFBooleanTrue: CFTypeRef;
    static kCFBooleanFalse: CFTypeRef;
    fn CFStringCreateWithCString(
        alloc: CFTypeRef,
        c_str: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> bool;
    fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> CFTypeRef;
    fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
    fn CFNumberGetValue(number: CFNumberRef, the_type: i32, value_ptr: *mut c_void) -> bool;
    fn CFDataGetLength(the_data: CFDataRef) -> isize;
    fn CFDataGetBytePtr(the_data: CFDataRef) -> *const u8;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: CFRunLoopRef);
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFMachPortCreateRunLoopSource(
        alloc: CFTypeRef,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    static kCFRunLoopCommonModes: CFStringRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active: *mut CGDirectDisplayID,
        count: *mut u32,
    ) -> i32;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    fn CGDisplayPixelsWide(display: CGDirectDisplayID) -> usize;
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGPreflightPostEventAccess() -> bool;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: CGWindowID) -> CFArrayRef;
    fn CGImageGetWidth(image: CGImageRef) -> usize;
    fn CGImageGetHeight(image: CGImageRef) -> usize;
    fn CGImageRelease(image: CGImageRef);
    fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
    fn CGColorSpaceRelease(space: CGColorSpaceRef);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: CGColorSpaceRef,
        bitmap_info: u32,
    ) -> CGContextRef;
    fn CGContextDrawImage(ctx: CGContextRef, rect: CGRect, image: CGImageRef);
    fn CGContextRelease(ctx: CGContextRef);

    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventSourceSetUserData(source: CGEventSourceRef, user_data: i64);
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: CGEventSourceRef, seconds: f64);

    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventSetLocation(event: CGEventRef, location: CGPoint);
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        event_type: u32,
        pos: CGPoint,
        button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        keycode: u16,
        key_down: bool,
    ) -> CGEventRef;
    // Non-variadic CoreGraphics API (macOS 10.13+): safe on both Apple Silicon (arm64) and x86_64.
    fn CGEventCreateScrollWheelEvent2(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(event: CGEventRef, len: usize, utf16: *const u16);
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGEventPostToPid(pid: i32, event: CGEventRef);
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: extern "C" fn(CGEventTapProxy, u32, CGEventRef, *mut c_void) -> CGEventRef,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventTapIsEnabled(tap: CFMachPortRef) -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementCopyParameterizedAttributeValue(
        element: AXUIElementRef,
        parameterized_attribute: CFStringRef,
        parameter: CFTypeRef,
        result: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementIsAttributeSettable(
        element: AXUIElementRef,
        attribute: CFStringRef,
        settable: *mut bool,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> i32;
    fn AXUIElementCopyActionNames(element: AXUIElementRef, names: *mut CFArrayRef) -> i32;
    fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> i32;
    fn AXUIElementCopyElementAtPosition(
        application: AXUIElementRef,
        x: f32,
        y: f32,
        element: *mut AXUIElementRef,
    ) -> i32;
    fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> i32;
    fn AXUIElementGetTypeID() -> usize;
    fn AXValueGetValue(value: AXValueRef, the_type: u32, value_ptr: *mut c_void) -> bool;
    fn AXValueCreate(the_type: u32, value_ptr: *const c_void) -> AXValueRef;
    fn AXValueGetTypeID() -> usize;
}

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn TISCopyCurrentKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISGetInputSourceProperty(source: CFTypeRef, key: CFStringRef) -> *const c_void;
    static kTISPropertyUnicodeKeyLayoutData: CFStringRef;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        key_layout_ptr: *const c_void,
        virtual_key_code: u16,
        key_action: u16,
        modifier_key_state: u32,
        keyboard_type: u32,
        key_translate_options: u32,
        dead_key_state: *mut u32,
        max_string_length: usize,
        actual_string_length: *mut usize,
        unicode_string: *mut u16,
    ) -> i32;
    fn IsSecureEventInputEnabled() -> bool;
}

extern "C" {
    fn pthread_main_np() -> libc::c_int;
}

// ---------------------------------------------------------------------------
// CoreFoundation / AX helper wrappers
// ---------------------------------------------------------------------------

fn cf_str(s: &str) -> CFStringRef {
    let cs = CString::new(s).unwrap_or_else(|_| CString::new("").unwrap());
    unsafe { CFStringCreateWithCString(ptr::null(), cs.as_ptr(), kCFStringEncodingUTF8) }
}

fn cf_to_string(cf: CFTypeRef) -> Option<String> {
    if cf.is_null() {
        return None;
    }
    let mut buf = [0i8; 2048];
    let ok = unsafe {
        CFStringGetCString(
            cf,
            buf.as_mut_ptr(),
            buf.len() as isize,
            kCFStringEncodingUTF8,
        )
    };
    if ok {
        Some(unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned())
    } else {
        None
    }
}

fn cf_dict_string(dict: CFDictionaryRef, key: &str) -> Option<String> {
    let k = cf_str(key);
    let val = unsafe { CFDictionaryGetValue(dict, k) };
    unsafe { CFRelease(k) };
    cf_to_string(val)
}

fn cf_dict_i32(dict: CFDictionaryRef, key: &str) -> Option<i32> {
    let k = cf_str(key);
    let val = unsafe { CFDictionaryGetValue(dict, k) };
    unsafe { CFRelease(k) };
    if val.is_null() {
        return None;
    }
    let mut out = 0i32;
    let ok =
        unsafe { CFNumberGetValue(val, kCFNumberSInt32Type, &mut out as *mut i32 as *mut c_void) };
    ok.then_some(out)
}

fn cf_dict_f64(dict: CFDictionaryRef, key: &str) -> Option<f64> {
    let k = cf_str(key);
    let val = unsafe { CFDictionaryGetValue(dict, k) };
    unsafe { CFRelease(k) };
    if val.is_null() {
        return None;
    }
    let mut out = 0f64;
    let ok = unsafe {
        CFNumberGetValue(val, kCFNumberFloat64Type, &mut out as *mut f64 as *mut c_void)
    };
    ok.then_some(out)
}

/// Real Darwin kernel process start time via `proc_pidinfo(pid, PROC_PIDTBSDINFO, ...)`.
fn process_start_time(pid: u32) -> Option<u64> {
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let ret = libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut c_void,
            size,
        );
        if ret != size || info.pbi_pid != pid {
            return None;
        }
        let us = info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec);
        Some(us.max(1))
    }
}

fn target_alive(b: TargetBinding) -> bool {
    process_start_time(b.pid) == Some(b.start_time)
}

fn ax_set_timeout(el: AXUIElementRef, secs: f32) {
    if !el.is_null() {
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(el, secs);
        }
    }
}

fn ax_copy_attr(el: AXUIElementRef, attr: &str) -> Option<CFTypeRef> {
    if el.is_null() {
        return None;
    }
    let k = cf_str(attr);
    let mut out: CFTypeRef = ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(el, k, &mut out) };
    unsafe { CFRelease(k) };
    (err == 0 && !out.is_null()).then_some(out)
}

fn ax_is_settable(el: AXUIElementRef, attr: &str) -> bool {
    if el.is_null() {
        return false;
    }
    let k = cf_str(attr);
    let mut ok = false;
    let err = unsafe { AXUIElementIsAttributeSettable(el, k, &mut ok) };
    unsafe { CFRelease(k) };
    err == 0 && ok
}

fn ax_set_attr(el: AXUIElementRef, attr: &str, value: CFTypeRef) -> bool {
    if el.is_null() {
        return false;
    }
    let k = cf_str(attr);
    let err = unsafe { AXUIElementSetAttributeValue(el, k, value) };
    unsafe { CFRelease(k) };
    err == 0
}

fn ax_set_string(el: AXUIElementRef, attr: &str, text: &str) -> bool {
    let val = cf_str(text);
    let ok = ax_set_attr(el, attr, val);
    unsafe { CFRelease(val) };
    ok
}

fn ax_string(el: AXUIElementRef, attr: &str) -> Option<String> {
    let val = ax_copy_attr(el, attr)?;
    let s = cf_to_string(val);
    unsafe { CFRelease(val) };
    s
}

fn ax_bool(el: AXUIElementRef, attr: &str) -> Option<bool> {
    let val = ax_copy_attr(el, attr)?;
    let is_true = unsafe { CFEqual(val, kCFBooleanTrue) };
    unsafe { CFRelease(val) };
    Some(is_true)
}

fn ax_pid(el: AXUIElementRef) -> Option<i32> {
    if el.is_null() {
        return None;
    }
    let mut pid = 0i32;
    let err = unsafe { AXUIElementGetPid(el, &mut pid) };
    (err == 0 && pid > 0).then_some(pid)
}

fn ax_actions(el: AXUIElementRef) -> Vec<String> {
    if el.is_null() {
        return Vec::new();
    }
    let mut arr: CFArrayRef = ptr::null();
    let err = unsafe { AXUIElementCopyActionNames(el, &mut arr) };
    if err != 0 || arr.is_null() {
        return Vec::new();
    }
    let count = unsafe { CFArrayGetCount(arr) };
    let mut out = Vec::with_capacity(count.max(0) as usize);
    for i in 0..count {
        let item = unsafe { CFArrayGetValueAtIndex(arr, i) };
        if let Some(s) = cf_to_string(item) {
            out.push(s);
        }
    }
    unsafe { CFRelease(arr) };
    out
}

fn ax_perform(el: AXUIElementRef, action: &str) -> bool {
    if el.is_null() {
        return false;
    }
    let act = cf_str(action);
    let err = unsafe { AXUIElementPerformAction(el, act) };
    unsafe { CFRelease(act) };
    err == 0
}

fn ax_frame(el: AXUIElementRef) -> Option<[f64; 4]> {
    let pos_ref = ax_copy_attr(el, "AXPosition")?;
    let size_ref = ax_copy_attr(el, "AXSize")?;
    let mut pt = CGPoint::default();
    let mut sz = CGSize::default();
    let ok1 = unsafe {
        CFGetTypeID(pos_ref) == AXValueGetTypeID()
            && AXValueGetValue(
                pos_ref,
                kAXValueCGPointType,
                &mut pt as *mut CGPoint as *mut c_void,
            )
    };
    let ok2 = unsafe {
        CFGetTypeID(size_ref) == AXValueGetTypeID()
            && AXValueGetValue(
                size_ref,
                kAXValueCGSizeType,
                &mut sz as *mut CGSize as *mut c_void,
            )
    };
    unsafe {
        CFRelease(pos_ref);
        CFRelease(size_ref);
    }
    (ok1
        && ok2
        && pt.x.is_finite()
        && pt.y.is_finite()
        && sz.width.is_finite()
        && sz.height.is_finite()
        && sz.width > 1.0
        && sz.height > 1.0)
        .then_some([pt.x, pt.y, sz.width, sz.height])
}

fn ax_read_range(el: AXUIElementRef) -> Option<CFRange> {
    let raw = ax_copy_attr(el, "AXSelectedTextRange")?;
    let mut range = CFRange::default();
    let ok = unsafe {
        CFGetTypeID(raw) == AXValueGetTypeID()
            && AXValueGetValue(
                raw,
                kAXValueCFRangeType,
                &mut range as *mut CFRange as *mut c_void,
            )
    };
    unsafe { CFRelease(raw) };
    ok.then_some(range)
}

fn ax_set_range(el: AXUIElementRef, range: CFRange) -> bool {
    let val = unsafe {
        AXValueCreate(
            kAXValueCFRangeType,
            &range as *const CFRange as *const c_void,
        )
    };
    if val.is_null() {
        return false;
    }
    let ok = ax_set_attr(el, "AXSelectedTextRange", val);
    unsafe { CFRelease(val) };
    ok
}

fn ax_is_text(el: AXUIElementRef) -> bool {
    let role = ax_string(el, "AXRole").unwrap_or_default();
    TEXT_ROLES.contains(&role.as_str())
}

fn ax_is_secure(el: AXUIElementRef) -> bool {
    let role = ax_string(el, "AXRole").unwrap_or_default();
    let subrole = ax_string(el, "AXSubrole").unwrap_or_default();
    mac_core::is_secure_role(&role, &subrole)
}

fn ax_snapshot(el: AXUIElementRef) -> Option<ElementSnapshot> {
    let pid = ax_pid(el)?;
    let role = ax_string(el, "AXRole").unwrap_or_default();
    let name = ax_string(el, "AXTitle")
        .or_else(|| ax_string(el, "AXDescription"))
        .unwrap_or_default();
    let frame = ax_frame(el)?;
    let enabled = ax_bool(el, "AXEnabled").unwrap_or(true);
    Some(ElementSnapshot {
        role,
        name,
        frame,
        enabled,
        pid,
    })
}

/// Enable `AXManualAccessibility = true` on Chromium / Electron apps so their DOM tree is exposed.
fn enable_manual_accessibility_for_pid(pid: i32, app_name: &str, force: bool) {
    if !force && !mac_core::needs_manual_accessibility(app_name) {
        return;
    }
    if pid <= 0 || pid == unsafe { libc::getpid() } {
        return;
    }
    let app = unsafe { AXUIElementCreateApplication(pid) };
    if app.is_null() {
        return;
    }
    ax_set_timeout(app, AX_MESSAGING_TIMEOUT_S);
    unsafe {
        let _ = ax_set_attr(app, "AXManualAccessibility", kCFBooleanTrue);
        CFRelease(app);
    }
}

/// Thread-safe RAII wrapper around a retained `AXUIElementRef`.
struct RetainedAx(usize);

impl RetainedAx {
    fn from_owned(ptr: AXUIElementRef) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr as usize))
        }
    }

    fn retain(ptr: AXUIElementRef) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            unsafe { CFRetain(ptr) };
            Some(Self(ptr as usize))
        }
    }

    fn as_ptr(&self) -> AXUIElementRef {
        self.0 as AXUIElementRef
    }
}

impl Drop for RetainedAx {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe { CFRelease(self.0 as CFTypeRef) };
        }
    }
}

// ---------------------------------------------------------------------------
// Carbon Keyboard Layout Resolver (`KeyboardLayout.swift`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct MacKeyStroke {
    code: u16,
    flags: u64,
}

static LAYOUT_CACHE: OnceLock<Mutex<HashMap<String, MacKeyStroke>>> = OnceLock::new();

fn build_layout_table_for_source(source: CFTypeRef, kbd_type: u32) -> HashMap<String, MacKeyStroke> {
    let mut out = HashMap::new();
    if source.is_null() {
        return out;
    }
    let raw = unsafe { TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData) };
    if raw.is_null() {
        return out;
    }
    let data = raw as CFDataRef;
    let len = unsafe { CFDataGetLength(data) };
    let ptr = unsafe { CFDataGetBytePtr(data) };
    if len <= 0 || ptr.is_null() {
        return out;
    }
    let layout_ptr = ptr as *const c_void;
    let shift_mod: u32 = 2; // (shiftKey >> 8) & 0xff
    let option_mod: u32 = 8; // (optionKey >> 8) & 0xff
    let layers: [(u32, u64); 4] = [
        (0, 0),
        (shift_mod, kCGEventFlagMaskShift),
        (option_mod, kCGEventFlagMaskAlternate),
        (
            shift_mod | option_mod,
            kCGEventFlagMaskShift | kCGEventFlagMaskAlternate,
        ),
    ];
    let mut main_codes: Vec<u16> = (0u16..=50).collect();
    main_codes.extend_from_slice(&[93, 94]);
    let aux_codes: Vec<u16> = (65u16..128).collect();
    for codes in [&main_codes, &aux_codes] {
        for &(uc_mod, cg_flags) in &layers {
            for &code in codes {
                let mut dead = 0u32;
                let mut chars = [0u16; 4];
                let mut actual = 0usize;
                let err = unsafe {
                    UCKeyTranslate(
                        layout_ptr,
                        code,
                        kUCKeyActionDown,
                        uc_mod,
                        kbd_type,
                        kUCKeyTranslateNoDeadKeysMask,
                        &mut dead,
                        chars.len(),
                        &mut actual,
                        chars.as_mut_ptr(),
                    )
                };
                if err == 0 && actual == 1 {
                    if let Ok(s) = String::from_utf16(&chars[..1]) {
                        let low = s.to_lowercase();
                        if low.chars().count() == 1
                            && low.chars().next().is_some_and(|c| c as u32 >= 0x20)
                        {
                            out.entry(low).or_insert(MacKeyStroke {
                                code,
                                flags: cg_flags,
                            });
                        }
                    }
                }
            }
        }
    }
    out
}

/// Refresh Carbon keyboard layout table ONLY when executing on the main thread
/// (Carbon TIS asserts main-thread execution on macOS 13+).
fn warm_keyboard_layout_if_main() {
    if unsafe { pthread_main_np() } == 0 {
        return;
    }
    let kbd_type = unsafe { LMGetKbdType() } as u32;
    let src = unsafe { TISCopyCurrentKeyboardLayoutInputSource() };
    let mut table = if !src.is_null() {
        let t = build_layout_table_for_source(src, kbd_type);
        unsafe { CFRelease(src) };
        t
    } else {
        HashMap::new()
    };
    let ascii = unsafe { TISCopyCurrentASCIICapableKeyboardLayoutInputSource() };
    if !ascii.is_null() {
        for (k, v) in build_layout_table_for_source(ascii, kbd_type) {
            table.entry(k).or_insert(v);
        }
        unsafe { CFRelease(ascii) };
    }
    let cell = LAYOUT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut g) = cell.lock() {
        *g = table;
    }
}

fn resolve_key_stroke(key: &str) -> Option<MacKeyStroke> {
    if key.chars().count() == 1 {
        warm_keyboard_layout_if_main();
        if let Some(cell) = LAYOUT_CACHE.get() {
            if let Ok(g) = cell.lock() {
                if let Some(&stroke) = g.get(&key.to_lowercase()) {
                    return Some(stroke);
                }
            }
        }
    }
    macos_keycode(key).map(|code| MacKeyStroke { code, flags: 0 })
}

fn modifier_flag_for(key: &str) -> u64 {
    match key {
        "cmd" | "rightcmd" => kCGEventFlagMaskCommand,
        "control" | "rightcontrol" => kCGEventFlagMaskControl,
        "option" | "rightoption" => kCGEventFlagMaskAlternate,
        "shift" | "rightshift" => kCGEventFlagMaskShift,
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Global CGEventTap Listen-Only Monitor Thread (`InputTap.swift`)
// ---------------------------------------------------------------------------

static TAP_SINK: OnceLock<Mutex<Option<mpsc::Sender<UserEvent>>>> = OnceLock::new();
static TAP_CLOCK: OnceLock<Instant> = OnceLock::new();
static TAP_TALK_ACTIVE: AtomicBool = AtomicBool::new(false);
static TAP_PORT: AtomicUsize = AtomicUsize::new(0);

fn tap_now() -> f64 {
    TAP_CLOCK.get_or_init(Instant::now).elapsed().as_secs_f64()
}

extern "C" fn mac_event_tap_cb(
    _proxy: CGEventTapProxy,
    ev_type: u32,
    event: CGEventRef,
    _user_info: *mut c_void,
) -> CGEventRef {
    // Re-enable immediately if macOS disabled our tap due to timeout or user input!
    if ev_type == CG_EVENT_TAP_DISABLED_BY_TIMEOUT
        || ev_type == CG_EVENT_TAP_DISABLED_BY_USER_INPUT
    {
        let port = TAP_PORT.load(Ordering::SeqCst);
        if port != 0 {
            unsafe { CGEventTapEnable(port as CFMachPortRef, true) };
        }
        return event;
    }

    let tag = unsafe { CGEventGetIntegerValueField(event, kCGEventSourceUserData) };
    let t = tap_now();
    let flags = unsafe { CGEventGetFlags(event) };

    let emit = |ue: UserEvent| {
        if let Some(cell) = TAP_SINK.get() {
            if let Ok(g) = cell.lock() {
                if let Some(tx) = g.as_ref() {
                    let _ = tx.send(ue);
                }
            }
        }
    };

    match ev_type {
        kCGEventKeyDown => {
            let keycode = unsafe { CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode) };
            // Option+Space push-to-talk on macOS (avoids colliding with macOS Ctrl+Space IME switch)
            if tag != EVENT_TAG
                && keycode == 0x31
                && (flags & kCGEventFlagMaskAlternate) != 0
                && (flags & (kCGEventFlagMaskCommand | kCGEventFlagMaskControl)) == 0
            {
                if !TAP_TALK_ACTIVE.swap(true, Ordering::SeqCst) {
                    emit(UserEvent {
                        kind: UserEventKind::TalkHotkey { pressed: true },
                        tag,
                        t,
                    });
                }
            }
            emit(UserEvent {
                kind: UserEventKind::KeyDown {
                    escape: keycode == 0x35,
                },
                tag,
                t,
            });
        }
        kCGEventKeyUp => {
            let keycode = unsafe { CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode) };
            if keycode == 0x31 && TAP_TALK_ACTIVE.swap(false, Ordering::SeqCst) {
                emit(UserEvent {
                    kind: UserEventKind::TalkHotkey { pressed: false },
                    tag,
                    t,
                });
            }
            emit(UserEvent {
                kind: UserEventKind::KeyUp,
                tag,
                t,
            });
        }
        kCGEventLeftMouseDown | kCGEventRightMouseDown | kCGEventOtherMouseDown => {
            emit(UserEvent {
                kind: UserEventKind::MouseDown,
                tag,
                t,
            });
        }
        kCGEventLeftMouseUp | kCGEventRightMouseUp | kCGEventOtherMouseUp => {
            emit(UserEvent {
                kind: UserEventKind::MouseUp,
                tag,
                t,
            });
        }
        kCGEventMouseMoved | kCGEventLeftMouseDragged | kCGEventRightMouseDragged => {
            emit(UserEvent {
                kind: UserEventKind::MouseMove,
                tag,
                t,
            });
        }
        kCGEventScrollWheel => {
            emit(UserEvent {
                kind: UserEventKind::Scroll,
                tag,
                t,
            });
        }
        _ => {}
    }
    event
}

struct MacEventTapMonitor {
    rx: mpsc::Receiver<UserEvent>,
    run_loop: usize,
    tap_port: usize,
}

impl MacEventTapMonitor {
    fn start() -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let cell = TAP_SINK.get_or_init(|| Mutex::new(None));
        *cell.lock().map_err(|_| "tap sink poisoned")? = Some(tx);
        tap_now();

        let (ready_tx, ready_rx) = mpsc::channel::<Result<(usize, usize), String>>();
        std::thread::Builder::new()
            .name("pi-dive-mac-tap".into())
            .spawn(move || unsafe {
                let mask: u64 = (1 << kCGEventKeyDown)
                    | (1 << kCGEventKeyUp)
                    | (1 << kCGEventLeftMouseDown)
                    | (1 << kCGEventLeftMouseUp)
                    | (1 << kCGEventRightMouseDown)
                    | (1 << kCGEventRightMouseUp)
                    | (1 << kCGEventOtherMouseDown)
                    | (1 << kCGEventOtherMouseUp)
                    | (1 << kCGEventMouseMoved)
                    | (1 << kCGEventLeftMouseDragged)
                    | (1 << kCGEventScrollWheel);
                let tap = CGEventTapCreate(
                    kCGSessionEventTap,
                    kCGHeadInsertEventTap,
                    kCGEventTapOptionListenOnly,
                    mask,
                    mac_event_tap_cb,
                    ptr::null_mut(),
                );
                if tap.is_null() {
                    let _ = ready_tx.send(Err(
                        "无法创建 macOS 事件监听（请在 系统设置 -> 隐私与安全性 -> 辅助功能 / 输入监控 中允许本应用）".into(),
                    ));
                    return;
                }
                TAP_PORT.store(tap as usize, Ordering::SeqCst);
                CGEventTapEnable(tap, true);
                if !CGEventTapIsEnabled(tap) {
                    TAP_PORT.store(0, Ordering::SeqCst);
                    CFRelease(tap);
                    let _ = ready_tx.send(Err("macOS 事件监听未能激活，请检查辅助功能权限".into()));
                    return;
                }
                let src = CFMachPortCreateRunLoopSource(ptr::null(), tap, 0);
                let rl = CFRunLoopGetCurrent();
                CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes);
                let _ = ready_tx.send(Ok((rl as usize, tap as usize)));
                CFRunLoopRun();
                TAP_PORT.store(0, Ordering::SeqCst);
                CFRelease(src);
                CFRelease(tap);
            })
            .map_err(|e| format!("spawn mac event tap: {e}"))?;

        let (run_loop, tap_port) = ready_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "mac event tap timeout".to_string())??;
        Ok(Self {
            rx,
            run_loop,
            tap_port,
        })
    }

    fn is_enabled(&self) -> bool {
        if self.tap_port == 0 {
            return false;
        }
        let enabled = unsafe { CGEventTapIsEnabled(self.tap_port as CFMachPortRef) };
        if !enabled {
            unsafe { CGEventTapEnable(self.tap_port as CFMachPortRef, true) };
            return unsafe { CGEventTapIsEnabled(self.tap_port as CFMachPortRef) };
        }
        true
    }

    fn drain(&self) -> Vec<UserEvent> {
        let _ = self.is_enabled();
        self.rx.try_iter().collect()
    }
}

impl Drop for MacEventTapMonitor {
    fn drop(&mut self) {
        if let Some(cell) = TAP_SINK.get() {
            if let Ok(mut g) = cell.lock() {
                *g = None;
            }
        }
        unsafe {
            CFRunLoopStop(self.run_loop as CFRunLoopRef);
        }
    }
}

// ---------------------------------------------------------------------------
// Dynamic CGWindowListCreateImage + macOS 15+ screencapture fallback
// ---------------------------------------------------------------------------

type CGWindowListCreateImageFn =
    unsafe extern "C" fn(CGRect, u32, CGWindowID, u32) -> CGImageRef;

fn capture_region_bgra(region: [f64; 4]) -> Result<Bgra, String> {
    // 1. Dynamic lookup so we never fail linking on macOS 15+ SDKs where the header marks it unavailable.
    let sym = unsafe {
        let cname = CString::new("CGWindowListCreateImage").unwrap();
        libc::dlsym(libc::RTLD_DEFAULT, cname.as_ptr())
    };
    if !sym.is_null() {
        let create_image: CGWindowListCreateImageFn = unsafe { std::mem::transmute(sym) };
        let rect = CGRect {
            origin: CGPoint {
                x: region[0],
                y: region[1],
            },
            size: CGSize {
                width: region[2],
                height: region[3],
            },
        };
        let cg_img = unsafe {
            create_image(
                rect,
                kCGWindowListOptionOnScreenOnly,
                kCGNullWindowID,
                kCGWindowImageDefault,
            )
        };
        if !cg_img.is_null() {
            let w = unsafe { CGImageGetWidth(cg_img) } as u32;
            let h = unsafe { CGImageGetHeight(cg_img) } as u32;
            let res = if w > 0 && h > 0 {
                // Render through an explicit 8-bit BGRA bitmap context so P3/10-bit/HDR/Retina
                // displays always convert cleanly into 32-bit BGRA pixels.
                let bytes_per_row = (w as usize).saturating_mul(4);
                let mut data = vec![0u8; bytes_per_row.saturating_mul(h as usize)];
                let cs = unsafe { CGColorSpaceCreateDeviceRGB() };
                let bitmap_info = kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst;
                let ctx = if !cs.is_null() {
                    unsafe {
                        CGBitmapContextCreate(
                            data.as_mut_ptr() as *mut c_void,
                            w as usize,
                            h as usize,
                            8,
                            bytes_per_row,
                            cs,
                            bitmap_info,
                        )
                    }
                } else {
                    ptr::null()
                };
                if !ctx.is_null() {
                    let draw_rect = CGRect {
                        origin: CGPoint { x: 0.0, y: 0.0 },
                        size: CGSize {
                            width: w as f64,
                            height: h as f64,
                        },
                    };
                    unsafe {
                        CGContextDrawImage(ctx, draw_rect, cg_img);
                        CGContextRelease(ctx);
                        CGColorSpaceRelease(cs);
                    }
                    Ok(Bgra {
                        width: w,
                        height: h,
                        data,
                    })
                } else {
                    unsafe {
                        if !cs.is_null() {
                            CGColorSpaceRelease(cs);
                        }
                    }
                    Err("macOS CGBitmapContextCreate failed".into())
                }
            } else {
                Err("macOS CGImage dimensions empty".into())
            };
            unsafe {
                CGImageRelease(cg_img);
            }
            if res.is_ok() {
                return res;
            }
        }
    }

    // 2. Seamless macOS 15+ fallback via native `/usr/sbin/screencapture -x -t png -R x,y,w,h`
    let tmp = std::env::temp_dir().join(format!(
        "pi-dive-cap-{}-{}.png",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let rect_arg = format!(
        "{},{},{},{}",
        region[0].round() as i64,
        region[1].round() as i64,
        region[2].round().max(1.0) as i64,
        region[3].round().max(1.0) as i64
    );
    let status = std::process::Command::new("/usr/sbin/screencapture")
        .args(["-x", "-t", "png", "-R", &rect_arg])
        .arg(&tmp)
        .status()
        .map_err(|e| format!("macOS screencapture 启动失败: {e}"))?;
    let bytes = std::fs::read(&tmp);
    let _ = std::fs::remove_file(&tmp);
    if !status.success() {
        return Err("macOS 截屏失败（请确认已授予「屏幕与系统音频录制」权限）".into());
    }
    let png = bytes.map_err(|e| format!("读取 macOS 截屏缓存失败: {e}"))?;
    let dyn_img = image::load_from_memory(&png)
        .map_err(|e| format!("解析 macOS 截屏图像失败: {e}"))?
        .to_rgba8();
    let (w, h) = dyn_img.dimensions();
    let mut bgra = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px in dyn_img.pixels() {
        bgra.push(px[2]);
        bgra.push(px[1]);
        bgra.push(px[0]);
        bgra.push(px[3]);
    }
    Ok(Bgra {
        width: w,
        height: h,
        data: bgra,
    })
}

// ---------------------------------------------------------------------------
// Live AX Element Store & SelectedAll verification state
// ---------------------------------------------------------------------------

struct LiveMacElement {
    handle: RetainedAx,
    snapshot: ElementSnapshot,
}

struct SelectedAllState {
    pid: i32,
    field: RetainedAx,
    range: CFRange,
    value_len_utf16: usize,
    value_hash: u64,
}

fn quick_hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

struct MacExecState {
    source: usize, // CGEventSourceRef
    held: Held,
    down_strokes: HashMap<String, MacKeyStroke>,
    last_point: Option<CGPoint>,
    last_click: Option<(Instant, CGPoint, Button, i64)>,
    last_pid: Option<i32>,
    last_focused: Option<RetainedAx>,
    selected_all: Option<SelectedAllState>,
    live_elements: HashMap<u32, LiveMacElement>,
}

impl MacExecState {
    fn new() -> Self {
        let src = unsafe {
            let s = CGEventSourceCreate(kCGEventSourceStatePrivate);
            if !s.is_null() {
                CGEventSourceSetUserData(s, EVENT_TAG);
                CGEventSourceSetLocalEventsSuppressionInterval(s, 0.0);
            }
            s as usize
        };
        Self {
            source: src,
            held: Held::default(),
            down_strokes: HashMap::new(),
            last_point: None,
            last_click: None,
            last_pid: None,
            last_focused: None,
            selected_all: None,
            live_elements: HashMap::new(),
        }
    }

    fn source_ptr(&self) -> CGEventSourceRef {
        self.source as CGEventSourceRef
    }

    fn current_flags(&self) -> u64 {
        let mut f = 0u64;
        for k in self.held.keys() {
            f |= modifier_flag_for(k);
        }
        f
    }

    fn post_planned_events(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        pid_target: Option<i32>,
        app_only: bool,
    ) -> Result<(), String> {
        let src = self.source_ptr();
        for ev in events {
            match ev {
                PlannedEvent::Sleep { ms } => {
                    if *ms > 0 {
                        std::thread::sleep(Duration::from_millis(*ms));
                    }
                }
                PlannedEvent::MouseMove { x, y } => {
                    let pt = CGPoint { x: *x, y: *y };
                    let (ev_type, btn) = match self.held.buttons().first().copied() {
                        Some(Button::Left) => (kCGEventLeftMouseDragged, kCGMouseButtonLeft),
                        Some(Button::Right) => (kCGEventRightMouseDragged, kCGMouseButtonRight),
                        Some(Button::Middle) => (kCGEventOtherMouseDragged, kCGMouseButtonCenter),
                        None => (kCGEventMouseMoved, kCGMouseButtonLeft),
                    };
                    let cg = unsafe { CGEventCreateMouseEvent(src, ev_type, pt, btn) };
                    self.deliver_mouse(cg, pt, mode, pid_target)?;
                    self.last_point = Some(pt);
                    self.held.apply(ev);
                }
                PlannedEvent::MouseDown { button } | PlannedEvent::MouseUp { button } => {
                    let is_down = matches!(ev, PlannedEvent::MouseDown { .. });
                    let pt = self.last_point.unwrap_or_else(current_pointer_cg);
                    let click_state = if is_down {
                        let now = Instant::now();
                        let next = match self.last_click {
                            Some((t, prev_pt, prev_btn, prev_count))
                                if prev_btn == *button
                                    && now.duration_since(t) <= Duration::from_millis(450)
                                    && (prev_pt.x - pt.x).abs() <= 4.0
                                    && (prev_pt.y - pt.y).abs() <= 4.0 =>
                            {
                                (prev_count + 1).min(3)
                            }
                            _ => 1,
                        };
                        self.last_click = Some((now, pt, *button, next));
                        next
                    } else {
                        self.last_click.map(|(_, _, _, c)| c).unwrap_or(1)
                    };
                    let (ev_type, btn) = match (button, is_down) {
                        (Button::Left, true) => (kCGEventLeftMouseDown, kCGMouseButtonLeft),
                        (Button::Left, false) => (kCGEventLeftMouseUp, kCGMouseButtonLeft),
                        (Button::Right, true) => (kCGEventRightMouseDown, kCGMouseButtonRight),
                        (Button::Right, false) => (kCGEventRightMouseUp, kCGMouseButtonRight),
                        (Button::Middle, true) => (kCGEventOtherMouseDown, kCGMouseButtonCenter),
                        (Button::Middle, false) => (kCGEventOtherMouseUp, kCGMouseButtonCenter),
                    };
                    let cg = unsafe { CGEventCreateMouseEvent(src, ev_type, pt, btn) };
                    if !cg.is_null() {
                        unsafe { CGEventSetIntegerValueField(cg, kCGMouseEventClickState, click_state) };
                    }
                    self.deliver_mouse(cg, pt, mode, pid_target)?;
                    self.held.apply(ev);
                }
                PlannedEvent::Scroll { dx, dy } => {
                    let pt = self.last_point.unwrap_or_else(current_pointer_cg);
                    let cg = unsafe {
                        CGEventCreateScrollWheelEvent2(
                            src,
                            kCGScrollEventUnitLine,
                            2,
                            (*dy).clamp(-200, 200) as i32,
                            (*dx).clamp(-200, 200) as i32,
                            0,
                        )
                    };
                    if !cg.is_null() {
                        unsafe { CGEventSetLocation(cg, pt) };
                    }
                    self.deliver_mouse(cg, pt, mode, pid_target)?;
                }
                PlannedEvent::KeyDown { key } => {
                    let mut chord: Vec<String> = self.held.keys().to_vec();
                    chord.push(key.clone());
                    if let Some(why) = mac_core::refused_chord(&chord, app_only) {
                        return Err(why.into());
                    }
                    let stroke = self
                        .down_strokes
                        .get(key)
                        .copied()
                        .or_else(|| resolve_key_stroke(key))
                        .ok_or_else(|| format!("unsupported macOS key '{key}'"))?;
                    let cg = unsafe { CGEventCreateKeyboardEvent(src, stroke.code, true) };
                    self.deliver_key(cg, self.current_flags() | stroke.flags, mode, pid_target)?;
                    self.down_strokes.insert(key.clone(), stroke);
                    self.held.apply(ev);
                }
                PlannedEvent::KeyUp { key } => {
                    let stroke = self
                        .down_strokes
                        .remove(key)
                        .or_else(|| resolve_key_stroke(key))
                        .ok_or_else(|| format!("unsupported macOS key '{key}'"))?;
                    self.held.apply(ev);
                    let cg = unsafe { CGEventCreateKeyboardEvent(src, stroke.code, false) };
                    self.deliver_key(cg, self.current_flags() | stroke.flags, mode, pid_target)?;
                }
                PlannedEvent::Unicode { text } => {
                    if mac_core::shortcut_modifier_held(self.held.keys()) {
                        return Err(mac_core::MODIFIED_TYPE_REFUSED.into());
                    }
                    let utf16: Vec<u16> = text.encode_utf16().collect();
                    let flags = self.current_flags();
                    for chunk in utf16.chunks(16) {
                        let dn = unsafe { CGEventCreateKeyboardEvent(src, 0, true) };
                        if !dn.is_null() {
                            unsafe {
                                CGEventKeyboardSetUnicodeString(dn, chunk.len(), chunk.as_ptr());
                            }
                            self.deliver_key(dn, flags, mode, pid_target)?;
                        }
                        let up = unsafe { CGEventCreateKeyboardEvent(src, 0, false) };
                        if !up.is_null() {
                            unsafe {
                                CGEventKeyboardSetUnicodeString(up, chunk.len(), chunk.as_ptr());
                            }
                            self.deliver_key(up, flags, mode, pid_target)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn deliver_mouse(
        &self,
        cg: CGEventRef,
        pt: CGPoint,
        mode: Mode,
        pid_target: Option<i32>,
    ) -> Result<(), String> {
        if cg.is_null() {
            return Err("could not create CGMouseEvent".into());
        }
        unsafe {
            CGEventSetIntegerValueField(cg, kCGEventSourceUserData, EVENT_TAG);
            CGEventSetFlags(cg, self.current_flags());
            if mode == Mode::Background {
                if let Some(pid) = pid_target {
                    // Crucial Freefall macOS fix: CGEventPostToPid skips WindowServer hit-testing,
                    // so AppKit drops clicks unless fields 91 & 92 name the target window!
                    if let Some(wid) = window_id_at(pid, pt) {
                        CGEventSetIntegerValueField(cg, CG_MOUSE_WINDOW_UNDER_POINTER, wid as i64);
                        CGEventSetIntegerValueField(cg, CG_MOUSE_WINDOW_THAT_CAN_HANDLE, wid as i64);
                    }
                    CGEventPostToPid(pid, cg);
                }
            } else {
                CGEventPost(kCGHIDEventTap, cg);
            }
            CFRelease(cg as CFTypeRef);
        }
        Ok(())
    }

    fn deliver_key(
        &self,
        cg: CGEventRef,
        flags: u64,
        mode: Mode,
        pid_target: Option<i32>,
    ) -> Result<(), String> {
        if cg.is_null() {
            return Err("could not create CGKeyboardEvent".into());
        }
        unsafe {
            CGEventSetIntegerValueField(cg, kCGEventSourceUserData, EVENT_TAG);
            CGEventSetFlags(cg, flags);
            if let Some(pid) = pid_target {
                if mode == Mode::Background {
                    CGEventPostToPid(pid, cg);
                } else {
                    // Private Drive routes keys directly to the bound pid so Spotlight/panels never intercept them.
                    CGEventPostToPid(pid, cg);
                }
            } else {
                CGEventPost(kCGHIDEventTap, cg);
            }
            CFRelease(cg as CFTypeRef);
        }
        Ok(())
    }

    fn release_all(&mut self) {
        let evs = self.held.let_go_events();
        if !evs.is_empty() {
            let _ = self.post_planned_events(&evs, Mode::Drive, None, false);
        }
        self.held.clear();
        self.down_strokes.clear();
        self.selected_all = None;
    }
}

impl Drop for MacExecState {
    fn drop(&mut self) {
        if self.source != 0 {
            unsafe { CFRelease(self.source as CFTypeRef) };
        }
    }
}

fn current_pointer_cg() -> CGPoint {
    unsafe {
        let ev = CGEventCreate(ptr::null());
        if ev.is_null() {
            return CGPoint::default();
        }
        let pt = CGEventGetLocation(ev);
        CFRelease(ev as CFTypeRef);
        pt
    }
}

/// Find the target process's on-screen window under `pt`, or its frontmost layer-0 window.
fn window_id_at(pid: i32, pt: CGPoint) -> Option<CGWindowID> {
    let arr = unsafe {
        CGWindowListCopyWindowInfo(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID,
        )
    };
    if arr.is_null() {
        return None;
    }
    let mut fallback: Option<CGWindowID> = None;
    let mut found: Option<CGWindowID> = None;
    let count = unsafe { CFArrayGetCount(arr) };
    for i in 0..count {
        let dict = unsafe { CFArrayGetValueAtIndex(arr, i) };
        if dict.is_null() {
            continue;
        }
        if cf_dict_i32(dict, "kCGWindowOwnerPID") != Some(pid) {
            continue;
        }
        if cf_dict_i32(dict, "kCGWindowLayer") != Some(0) {
            continue;
        }
        let Some(wid) = cf_dict_i32(dict, "kCGWindowNumber").map(|v| v as CGWindowID) else {
            continue;
        };
        let k_bounds = cf_str("kCGWindowBounds");
        let b = unsafe { CFDictionaryGetValue(dict, k_bounds) };
        unsafe { CFRelease(k_bounds) };
        if !b.is_null() {
            let x = cf_dict_f64(b, "X").unwrap_or(0.0);
            let y = cf_dict_f64(b, "Y").unwrap_or(0.0);
            let w = cf_dict_f64(b, "Width").unwrap_or(0.0);
            let h = cf_dict_f64(b, "Height").unwrap_or(0.0);
            if pt.x >= x && pt.y >= y && pt.x < x + w && pt.y < y + h {
                found = Some(wid);
                break;
            }
        }
        if fallback.is_none() {
            fallback = Some(wid);
        }
    }
    unsafe { CFRelease(arr) };
    found.or(fallback)
}

// ---------------------------------------------------------------------------
// Secure Field Masking (`SecureFieldMask.swift`)
// ---------------------------------------------------------------------------

fn scan_secure_rects_for_pid(pid: i32, app_name: &str) -> Vec<[f64; 4]> {
    let mut out = Vec::new();
    if !unsafe { AXIsProcessTrusted() } || pid <= 0 {
        return out;
    }
    enable_manual_accessibility_for_pid(pid, app_name, false);

    // 1. Check focused element (including AXWebArea -> AXFocusedUIElement / caret)
    let app = unsafe { AXUIElementCreateApplication(pid) };
    if app.is_null() {
        return out;
    }
    ax_set_timeout(app, AX_SECURE_TIMEOUT_S);
    if let Some(foc) = ax_copy_attr(app, "AXFocusedUIElement") {
        ax_set_timeout(foc, AX_SECURE_TIMEOUT_S);
        let role = ax_string(foc, "AXRole").unwrap_or_default();
        let subrole = ax_string(foc, "AXSubrole").unwrap_or_default();
        if mac_core::is_secure_role(&role, &subrole) {
            if let Some(r) = ax_frame(foc) {
                out.push([r[0] - 2.0, r[1] - 2.0, r[2] + 4.0, r[3] + 4.0]);
            }
        } else if role == "AXWebArea" {
            // Ask web area for its own focused child or caret element
            if let Some(inner) = ax_copy_attr(foc, "AXFocusedUIElement") {
                ax_set_timeout(inner, AX_SECURE_TIMEOUT_S);
                if ax_is_secure(inner) {
                    if let Some(r) = ax_frame(inner) {
                        out.push([r[0] - 2.0, r[1] - 2.0, r[2] + 4.0, r[3] + 4.0]);
                    }
                }
                unsafe { CFRelease(inner) };
            } else if let Some(range) = ax_copy_attr(foc, "AXSelectedTextMarkerRange") {
                type TypeIdFn = unsafe extern "C" fn() -> usize;
                type CopyStartFn = unsafe extern "C" fn(CFTypeRef) -> CFTypeRef;
                let type_id_sym = unsafe {
                    let name = CString::new("AXTextMarkerRangeGetTypeID").unwrap();
                    libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr())
                };
                let copy_start_sym = unsafe {
                    let name = CString::new("AXTextMarkerRangeCopyStartMarker").unwrap();
                    libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr())
                };
                if !type_id_sym.is_null() && !copy_start_sym.is_null() {
                    let get_type_id: TypeIdFn = unsafe { std::mem::transmute(type_id_sym) };
                    let copy_start: CopyStartFn = unsafe { std::mem::transmute(copy_start_sym) };
                    if unsafe { CFGetTypeID(range) == get_type_id() } {
                        let start = unsafe { copy_start(range) };
                        if !start.is_null() {
                            let k = cf_str("AXUIElementForTextMarker");
                            let mut el: CFTypeRef = ptr::null();
                            let err = unsafe {
                                AXUIElementCopyParameterizedAttributeValue(foc, k, start, &mut el)
                            };
                            unsafe {
                                CFRelease(k);
                                CFRelease(start);
                            }
                            if err == 0 && !el.is_null() {
                                ax_set_timeout(el, AX_SECURE_TIMEOUT_S);
                                if ax_is_secure(el) {
                                    if let Some(r) = ax_frame(el) {
                                        out.push([r[0] - 2.0, r[1] - 2.0, r[2] + 4.0, r[3] + 4.0]);
                                    }
                                }
                                unsafe { CFRelease(el) };
                            }
                        }
                    }
                }
                unsafe { CFRelease(range) };
            }
        }
        unsafe { CFRelease(foc) };
    }

    // 2. Bounded scan of visible windows for any other AXSecureTextField (1500 nodes / 250ms budget)
    let deadline = Instant::now() + Duration::from_millis(250);
    let mut stack: Vec<(AXUIElementRef, usize)> = vec![(app, 0)];
    let mut seen = 0usize;
    while let Some((node, depth)) = stack.pop() {
        if seen >= 1500 || Instant::now() >= deadline || depth > 14 {
            unsafe { CFRelease(node) };
            continue;
        }
        seen += 1;
        ax_set_timeout(node, AX_SECURE_TIMEOUT_S);
        if depth > 0 && ax_is_secure(node) {
            if let Some(r) = ax_frame(node) {
                out.push([r[0] - 2.0, r[1] - 2.0, r[2] + 4.0, r[3] + 4.0]);
            }
            unsafe { CFRelease(node) };
            continue;
        }
        let attr = if depth == 0 { "AXWindows" } else { "AXChildren" };
        if let Some(children) = ax_copy_attr(node, attr) {
            let count = unsafe { CFArrayGetCount(children) };
            for i in (0..count).rev() {
                let child = unsafe { CFArrayGetValueAtIndex(children, i) };
                if !child.is_null() {
                    stack.push((unsafe { CFRetain(child) }, depth + 1));
                }
            }
            unsafe { CFRelease(children) };
        }
        unsafe { CFRelease(node) };
    }
    for (node, _) in stack {
        unsafe { CFRelease(node) };
    }
    out
}

// ---------------------------------------------------------------------------
// AX Actions (`Executor.swift` parity: elementOrDeepest, axClick, axType, selectAll, axPress)
// ---------------------------------------------------------------------------

fn ax_element_or_deepest(app: AXUIElementRef, pt: CGPoint) -> Option<RetainedAx> {
    let mut raw: AXUIElementRef = ptr::null();
    let err = unsafe { AXUIElementCopyElementAtPosition(app, pt.x as f32, pt.y as f32, &mut raw) };
    if err != 0 || raw.is_null() {
        return None;
    }
    ax_set_timeout(raw, AX_MESSAGING_TIMEOUT_S);
    // Refine downwards to the smallest child whose frame contains `pt` (depth <= 8)
    let mut best = raw;
    let mut best_area = ax_frame(best)
        .map(|f| f[2] * f[3])
        .unwrap_or(f64::INFINITY);
    let mut cur = best;
    for _ in 0..8 {
        let Some(children) = ax_copy_attr(cur, "AXChildren") else {
            break;
        };
        let count = unsafe { CFArrayGetCount(children) };
        let mut next_child: Option<(AXUIElementRef, f64)> = None;
        for i in 0..count.min(64) {
            let ch = unsafe { CFArrayGetValueAtIndex(children, i) };
            if ch.is_null() {
                continue;
            }
            ax_set_timeout(ch, AX_MESSAGING_TIMEOUT_S);
            if let Some(f) = ax_frame(ch) {
                if pt.x >= f[0] && pt.y >= f[1] && pt.x <= f[0] + f[2] && pt.y <= f[1] + f[3] {
                    let area = f[2] * f[3];
                    if area <= best_area {
                        next_child = Some((ch, area));
                        best_area = area;
                    }
                }
            }
        }
        if let Some((ch, _)) = next_child {
            unsafe { CFRetain(ch) };
            if best != raw {
                unsafe { CFRelease(best) };
            }
            best = ch;
            cur = ch;
            unsafe { CFRelease(children) };
        } else {
            unsafe { CFRelease(children) };
            break;
        }
    }
    if best != raw {
        unsafe { CFRelease(raw) };
    }
    RetainedAx::from_owned(best)
}

fn ax_click_node(hit: AXUIElementRef, state: &mut MacExecState) -> Option<String> {
    let mut cur = RetainedAx::retain(hit)?;
    for _ in 0..4 {
        let ptr = cur.as_ptr();
        ax_set_timeout(ptr, AX_MESSAGING_TIMEOUT_S);
        if ax_is_text(ptr) {
            if unsafe { ax_set_attr(ptr, "AXFocused", kCFBooleanTrue) } {
                state.last_focused = RetainedAx::retain(ptr);
                return Some("ax-focus".into());
            }
            return None;
        }
        let role = ax_string(ptr, "AXRole").unwrap_or_default();
        if PRESS_ROLES.contains(&role.as_str())
            && ax_actions(ptr).iter().any(|a| a == "AXPress")
            && ax_perform(ptr, "AXPress")
        {
            return Some("ax-press".into());
        }
        let Some(parent) = ax_copy_attr(ptr, "AXParent") else {
            break;
        };
        cur = RetainedAx::from_owned(parent)?;
    }
    None
}

fn wait_for_ax_value<F>(node: AXUIElementRef, accept: F) -> Option<String>
where
    F: Fn(&str) -> bool,
{
    let polls = (AX_TYPE_SETTLE_MS / 10) as usize;
    for attempt in 0..=polls {
        if let Some(after) = ax_string(node, "AXValue") {
            if accept(&after) {
                return Some(after);
            }
        }
        if attempt < polls {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    None
}

fn ax_type_into_node(node: AXUIElementRef, text: &str) -> Option<String> {
    if text.is_empty() || node.is_null() {
        return None;
    }
    ax_set_timeout(node, AX_MESSAGING_TIMEOUT_S);
    let secure = ax_is_secure(node);
    let before = if secure {
        String::new()
    } else {
        ax_string(node, "AXValue").unwrap_or_default()
    };

    // 1. Replace selection via `AXSelectedText` (inserts at caret like real typing)
    if ax_is_settable(node, "AXSelectedText") && ax_set_string(node, "AXSelectedText", text) {
        if secure {
            return Some("ax-insert".into());
        }
        if wait_for_ax_value(node, |after| mac_core::did_ax_insert(text, &before, after, false))
            .is_some()
        {
            return Some("ax-insert".into());
        }
    }

    // 2. Fallback to `AXValue` with Chromium/Electron `"\n"` empty-block stripping
    let next_val = mac_core::next_ax_value(&before, text);
    if ax_is_settable(node, "AXValue") && ax_set_string(node, "AXValue", &next_val) {
        if secure {
            return Some("ax-value".into());
        }
        if wait_for_ax_value(node, |after| mac_core::did_ax_insert(text, &before, after, true))
            .is_some()
        {
            return Some("ax-value".into());
        }
    }
    None
}

fn ax_select_all(pid: i32, node: AXUIElementRef) -> Result<SelectedAllState, String> {
    if ax_is_secure(node) {
        return Err("stale_target".into());
    }
    let value = ax_string(node, "AXValue").ok_or_else(|| "stale_target".to_string())?;
    let utf16_len = value.encode_utf16().count();
    let range = CFRange {
        location: 0,
        length: utf16_len as isize,
    };
    if !ax_is_settable(node, "AXSelectedTextRange")
        || !ax_set_range(node, range)
        || ax_read_range(node) != Some(range)
    {
        return Err("selection_unverified".into());
    }
    let retained = RetainedAx::retain(node).ok_or_else(|| "stale_target".to_string())?;
    Ok(SelectedAllState {
        pid,
        field: retained,
        range,
        value_len_utf16: utf16_len,
        value_hash: quick_hash(&value),
    })
}

fn ax_replace_selection(
    sel: &SelectedAllState,
    text: &str,
    pid: i32,
) -> Result<String, String> {
    if sel.pid != pid {
        return Err("stale_target".into());
    }
    let node = sel.field.as_ptr();
    let value = ax_string(node, "AXValue").ok_or_else(|| "stale_target".to_string())?;
    if value.encode_utf16().count() != sel.value_len_utf16
        || quick_hash(&value) != sel.value_hash
        || ax_read_range(node) != Some(sel.range)
    {
        return Err("stale_target".into());
    }
    let expected = mac_core::normalize_ax_text(text);
    for attr in ["AXSelectedText", "AXValue"] {
        if ax_is_settable(node, attr) && ax_set_string(node, attr, text) {
            if wait_for_ax_value(node, |after| mac_core::normalize_ax_text(after) == expected)
                .is_some()
            {
                return Ok(if attr == "AXSelectedText" {
                    "ax-insert".into()
                } else {
                    "ax-value".into()
                });
            }
        }
    }
    Err("replacement_unverified".into())
}

fn ax_press_key(key: &str, app: AXUIElementRef) -> Option<String> {
    let action = match key {
        "return" => "AXConfirm",
        "escape" => "AXCancel",
        _ => return None,
    };
    let foc = ax_copy_attr(app, "AXFocusedUIElement")?;
    ax_set_timeout(foc, AX_MESSAGING_TIMEOUT_S);
    let ok = ax_actions(foc).iter().any(|a| a == action) && ax_perform(foc, action);
    unsafe { CFRelease(foc) };
    ok.then(|| "ax-confirm".into())
}

fn is_focused_field_secure(pid: Option<i32>) -> bool {
    if !unsafe { AXIsProcessTrusted() } {
        return false;
    }
    let app = match pid {
        Some(p) => unsafe { AXUIElementCreateApplication(p) },
        None => {
            let sys = unsafe { AXUIElementCreateSystemWide() };
            let a = ax_copy_attr(sys, "AXFocusedApplication");
            unsafe { CFRelease(sys) };
            match a {
                Some(ptr) => ptr,
                None => return false,
            }
        }
    };
    if app.is_null() {
        return false;
    }
    ax_set_timeout(app, AX_SECURE_TIMEOUT_S);
    let res = if let Some(foc) = ax_copy_attr(app, "AXFocusedUIElement") {
        ax_set_timeout(foc, AX_SECURE_TIMEOUT_S);
        let secure = ax_is_secure(foc);
        unsafe { CFRelease(foc) };
        secure
    } else {
        false
    };
    unsafe { CFRelease(app) };
    res
}

// ---------------------------------------------------------------------------
// App / Folder / URL Resolution (`Executor.swift`, `ApplicationNames.swift`)
// ---------------------------------------------------------------------------

fn find_installed_mac_app(name: &str) -> Option<PathBuf> {
    let q = name.trim().trim_end_matches(".app").to_ascii_lowercase();
    if q.is_empty() {
        return None;
    }
    let mut dirs = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
        PathBuf::from("/System/Applications/Utilities"),
    ];
    if let Ok(home) = std::env::var("HOME") {
        dirs.push(PathBuf::from(home).join("Applications"));
    }
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("app") {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if stem == q || stem.contains(&q) {
                    return Some(path);
                }
            }
        }
    }
    None
}

fn expand_mac_folder(name: &str) -> Option<PathBuf> {
    let trimmed = name.trim();
    let home = std::env::var("HOME").ok().map(PathBuf::from)?;
    let candidate = match trimmed.to_ascii_lowercase().as_str() {
        "desktop" | "桌面" => home.join("Desktop"),
        "downloads" | "下载" => home.join("Downloads"),
        "documents" | "文档" => home.join("Documents"),
        "pictures" | "图片" => home.join("Pictures"),
        "home" | "~" => home,
        _ if trimmed.starts_with("~/") => home.join(trimmed.trim_start_matches("~/")),
        _ if trimmed.starts_with('/') => PathBuf::from(trimmed),
        _ => return None,
    };
    (candidate.is_dir() && candidate.extension().and_then(|e| e.to_str()) != Some("app"))
        .then_some(candidate)
}

// ---------------------------------------------------------------------------
// MacosDesktopBackend implementation
// ---------------------------------------------------------------------------

pub struct MacosDesktopBackend {
    monitor: Mutex<Option<MacEventTapMonitor>>,
    overlay_snapshot: Mutex<OverlaySnapshot>,
    frame_gate: Mutex<FrameGate>,
    exec: Mutex<MacExecState>,
}

impl Default for MacosDesktopBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MacosDesktopBackend {
    pub fn new() -> Self {
        warm_keyboard_layout_if_main();
        Self {
            monitor: Mutex::new(None),
            overlay_snapshot: Mutex::new(OverlaySnapshot::default()),
            frame_gate: Mutex::new(FrameGate::default()),
            exec: Mutex::new(MacExecState::new()),
        }
    }

    fn own_pid() -> u32 {
        unsafe { libc::getpid() as u32 }
    }

    fn list_windows_raw(&self, include_self: bool) -> Vec<(WindowInfo, CGWindowID)> {
        let arr = unsafe {
            CGWindowListCopyWindowInfo(
                kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
                kCGNullWindowID,
            )
        };
        if arr.is_null() {
            return Vec::new();
        }
        let me = Self::own_pid();
        let mut out = Vec::new();
        let count = unsafe { CFArrayGetCount(arr) };
        for i in 0..count {
            let dict = unsafe { CFArrayGetValueAtIndex(arr, i) };
            if dict.is_null() {
                continue;
            }
            let layer = cf_dict_i32(dict, "kCGWindowLayer").unwrap_or(-1);
            if layer != 0 {
                continue;
            }
            let pid = cf_dict_i32(dict, "kCGWindowOwnerPID").unwrap_or(0) as u32;
            if pid == 0 || (!include_self && pid == me) {
                continue;
            }
            let wid = cf_dict_i32(dict, "kCGWindowNumber").unwrap_or(0) as CGWindowID;
            let exe = cf_dict_string(dict, "kCGWindowOwnerName").unwrap_or_default();
            let title = cf_dict_string(dict, "kCGWindowName").unwrap_or_default();
            let k_bounds = cf_str("kCGWindowBounds");
            let bounds_dict = unsafe { CFDictionaryGetValue(dict, k_bounds) };
            unsafe { CFRelease(k_bounds) };
            if bounds_dict.is_null() {
                continue;
            }
            let x = cf_dict_f64(bounds_dict, "X").unwrap_or(0.0);
            let y = cf_dict_f64(bounds_dict, "Y").unwrap_or(0.0);
            let w = cf_dict_f64(bounds_dict, "Width").unwrap_or(0.0);
            let h = cf_dict_f64(bounds_dict, "Height").unwrap_or(0.0);
            if w > 1.0 && h > 1.0 {
                let start_time = process_start_time(pid).unwrap_or(pid as u64);
                out.push((
                    WindowInfo {
                        owner: TargetBinding { pid, start_time },
                        exe_name: exe,
                        title,
                        rect: [x, y, w, h],
                        on_screen: true,
                    },
                    wid,
                ));
            }
        }
        unsafe { CFRelease(arr) };
        out
    }

    fn pid_at_point(&self, pt: CGPoint) -> Option<i32> {
        for (w, _) in self.list_windows_raw(false) {
            let [x, y, rw, rh] = w.rect;
            if pt.x >= x && pt.y >= y && pt.x < x + rw && pt.y < y + rh {
                return Some(w.owner.pid as i32);
            }
        }
        None
    }

    fn bring_pid_forward(pid: i32) -> bool {
        let app = unsafe { AXUIElementCreateApplication(pid) };
        if app.is_null() {
            return false;
        }
        ax_set_timeout(app, AX_MESSAGING_TIMEOUT_S);
        let ok = unsafe { ax_set_attr(app, "AXFrontmost", kCFBooleanTrue) };
        unsafe { CFRelease(app) };
        ok
    }

    fn open_target(&self, target: &str, mode: Mode, bound: Option<TargetBinding>) -> Result<String, String> {
        if mode == Mode::Guide {
            return Err("guide mode refuses open".into());
        }
        let trimmed = target.trim();
        if let Some(reason) = crate::links::link_error(trimmed) {
            return Err(format!("bad_command: {reason}"));
        }
        let lower = trimmed.to_ascii_lowercase();
        let is_url =
            lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:");

        // Private mode restriction: only allow opening the bound target app or a URL strictly inside it
        let mut private_browser_app: Option<String> = None;
        if let Some(b) = bound {
            let bound_name = self
                .list_windows()
                .into_iter()
                .find(|w| w.owner.pid == b.pid)
                .map(|w| w.exe_name);
            if !is_url {
                let matches_bound = bound_name
                    .as_deref()
                    .map(|name| name.to_ascii_lowercase().contains(&lower))
                    .unwrap_or(false);
                if !matches_bound {
                    return Err("off_target_app: Private mode only opens the shared app".into());
                }
            } else if lower.starts_with("mailto:") {
                return Err("off_target_app: mailto is not opened in Private mode".into());
            } else {
                let is_known_browser = bound_name
                    .as_deref()
                    .map(|name| {
                        let nl = name.to_ascii_lowercase();
                        ["safari", "chrome", "edge", "firefox", "arc", "brave", "opera", "vivaldi"]
                            .iter()
                            .any(|b_name| nl.contains(b_name))
                    })
                    .unwrap_or(false);
                if is_known_browser {
                    private_browser_app = bound_name;
                } else {
                    return Err(
                        "off_target_app: Private mode refuses opening external URLs outside the shared app"
                            .into(),
                    );
                }
            }
        }

        if mode == Mode::DryRun {
            return Ok(format!("dry-run would open {trimmed}"));
        }

        let mut cmd = std::process::Command::new("/usr/bin/open");
        if mode == Mode::Background {
            cmd.arg("-g"); // Do not steal user focus in Background mode
        }
        if is_url {
            if let Some(ref browser_app) = private_browser_app {
                cmd.args(["-a", browser_app]).arg(trimmed);
            } else {
                cmd.arg(trimmed);
            }
        } else if let Some(folder) = expand_mac_folder(trimmed) {
            // Folders always open in Finder, never an arbitrary handler
            cmd.args(["-a", "Finder"]).arg(folder);
        } else if let Some(app_path) = find_installed_mac_app(trimmed) {
            cmd.arg(app_path);
        } else {
            cmd.arg("-a").arg(trimmed);
        }

        let status = cmd.status().map_err(|e| format!("open failed: {e}"))?;
        if !status.success() {
            return Err(format!("open_not_found: macOS open 退出码 {:?}", status.code()));
        }
        // Track opened app pid for subsequent Background keystrokes
        if !is_url {
            if let Ok((b, _)) = self.find_target_binding(trimmed) {
                if let Ok(mut st) = self.exec.lock() {
                    st.last_pid = Some(b.pid as i32);
                }
            }
        }
        Ok(format!("opened {trimmed}"))
    }

    fn execute_element_cmd(
        &self,
        cmd: &Command,
        mode: Mode,
        element: &AxElement,
        region: [f64; 4],
        frame_size: [u32; 2],
        state: &mut MacExecState,
    ) -> Result<String, String> {
        let Some(n) = element.n else {
            return Err("stale_target: element missing index".into());
        };
        let (handle, snapshot) = {
            let Some(live) = state.live_elements.get(&n) else {
                return Err("stale_target: element not in live table".into());
            };
            let handle = RetainedAx::retain(live.handle.as_ptr())
                .ok_or_else(|| "stale_target: invalid AX handle".to_string())?;
            (handle, live.snapshot.clone())
        };
        let ptr = handle.as_ptr();
        let current = ax_snapshot(ptr);
        if let Some(why) = mac_core::element_changed(&snapshot, current.as_ref()) {
            return Err(format!("stale_target: {why}"));
        }
        let pid = snapshot.pid;
        state.last_pid = Some(pid);

        match cmd.verb.as_str() {
            "el_press" => {
                if ax_perform(ptr, "AXPress") {
                    return Ok("ax: pressed".into());
                }
                if mode == Mode::Drive {
                    let (cx, cy) = snapshot.center();
                    let evs = vec![
                        PlannedEvent::MouseMove { x: cx, y: cy },
                        PlannedEvent::MouseDown {
                            button: Button::Left,
                        },
                        PlannedEvent::MouseUp {
                            button: Button::Left,
                        },
                    ];
                    state.post_planned_events(&evs, Mode::Drive, None, false)?;
                    return Ok("hid-events: clicked element center".into());
                }
                Err("ax_press_failed".into())
            }
            "el_focus" => {
                if unsafe { ax_set_attr(ptr, "AXFocused", kCFBooleanTrue) } {
                    state.last_focused = RetainedAx::retain(ptr);
                    return Ok("ax: focused".into());
                }
                if ax_perform(ptr, "AXPress") {
                    return Ok("ax: pressed to focus".into());
                }
                Err("ax_focus_failed".into())
            }
            "el_type" => {
                let text = cmd.str_arg("text").unwrap_or("");
                let _ = unsafe { ax_set_attr(ptr, "AXFocused", kCFBooleanTrue) };
                state.last_focused = RetainedAx::retain(ptr);
                if let Some(via) = ax_type_into_node(ptr, text) {
                    return Ok(format!("ax: {via}"));
                }
                if mode == Mode::Drive {
                    let map = Mapping {
                        region,
                        frame: frame_size,
                    };
                    let (cx, cy) = element.center();
                    let (gx, gy) = map.to_global(cx, cy)?;
                    let evs = vec![
                        PlannedEvent::MouseMove { x: gx, y: gy },
                        PlannedEvent::MouseDown {
                            button: Button::Left,
                        },
                        PlannedEvent::MouseUp {
                            button: Button::Left,
                        },
                        PlannedEvent::Unicode {
                            text: text.to_string(),
                        },
                    ];
                    state.post_planned_events(&evs, Mode::Drive, None, false)?;
                    return Ok("hid-events: typed into element".into());
                }
                Err("type_not_delivered: AX text write failed in background".into())
            }
            _ => Err(format!("bad_command: unexpected element verb {}", cmd.verb)),
        }
    }
}

impl DesktopBackend for MacosDesktopBackend {
    fn platform(&self) -> Platform {
        Platform::Macos
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        let mut ids = [0u32; 16];
        let mut count = 0u32;
        unsafe {
            let _ = CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut count);
        }
        let mut out = Vec::new();
        for (idx, &did) in ids.iter().take(count as usize).enumerate() {
            let bounds = unsafe { CGDisplayBounds(did) };
            let px_w = unsafe { CGDisplayPixelsWide(did) } as f64;
            let scale = if bounds.size.width > 0.0 {
                (px_w / bounds.size.width).max(1.0)
            } else {
                1.0
            };
            out.push(DisplayInfo {
                id: (idx + 1) as u32,
                width_pt: bounds.size.width.max(1.0),
                height_pt: bounds.size.height.max(1.0),
                scale,
                origin: [bounds.origin.x, bounds.origin.y],
            });
        }
        if out.is_empty() {
            out.push(DisplayInfo {
                id: 1,
                width_pt: 1440.0,
                height_pt: 900.0,
                scale: 2.0,
                origin: [0.0, 0.0],
            });
        }
        out
    }

    fn list_windows(&self) -> Vec<WindowInfo> {
        self.list_windows_raw(false)
            .into_iter()
            .map(|(w, _)| w)
            .collect()
    }

    fn frontmost_app(&self) -> Option<String> {
        self.list_windows().into_iter().next().map(|w| w.exe_name)
    }

    fn pointer_position(&self) -> Point {
        let pt = current_pointer_cg();
        Point { x: pt.x, y: pt.y }
    }

    fn find_target_binding(&self, app_name: &str) -> Result<(TargetBinding, String), String> {
        let q = app_name.trim().to_ascii_lowercase();
        for w in self.list_windows() {
            if w.exe_name.to_ascii_lowercase().contains(&q)
                || w.title.to_ascii_lowercase().contains(&q)
            {
                return Ok((w.owner, w.exe_name));
            }
        }
        Err(format!("未找到正在运行的 macOS 应用窗口 '{app_name}'"))
    }

    fn capture_frame(
        &self,
        scope: &CaptureScope,
        seq: u32,
        hide_password_managers: bool,
        max_width: u32,
    ) -> Result<CapturedFrame, String> {
        if !unsafe { CGPreflightScreenCaptureAccess() } {
            return Err("缺少 macOS 屏幕录制权限：请在 系统设置 -> 隐私与安全性 -> 屏幕与系统音频录制 中勾选本应用后重启".into());
        }
        let displays = self.displays();
        let display = displays
            .iter()
            .find(|d| d.id == scope.display())
            .or_else(|| displays.first())
            .cloned()
            .ok_or_else(|| "未检测到显示器".to_string())?;
        let wins_before = self.list_windows();
        let plan = plan_capture(scope, &display, &wins_before, hide_password_managers)?;

        let raw_bgra = capture_region_bgra(plan.region)?;
        let edge_limit = if max_width > 0 {
            max_width.min(MAX_EDGE)
        } else {
            MAX_EDGE
        };
        let fitted = frame_gate::fit(raw_bgra, edge_limit);
        let fw = fitted.width;
        let fh = fitted.height;
        let mut rgb = fitted.to_rgb24();

        if let Some(ref keep) = plan.keep {
            mask_outside(&mut rgb, fw, fh, 3, plan.region, keep);
        }

        let mut hide_rects = plan.hide.clone();
        if hide_password_managers {
            let wins_after = self.list_windows();
            hide_rects.extend(crate::privacy::visible_vault_rects(&wins_after));
        }

        // SecureFieldMask: black out visible AXSecureTextField bounds (never values)
        if let Some((pid, app_name)) = match scope {
            CaptureScope::Private { binding, name, .. } => Some((binding.pid as i32, name.clone())),
            CaptureScope::FullScreen { .. } => wins_before
                .first()
                .map(|w| (w.owner.pid as i32, w.exe_name.clone())),
        } {
            hide_rects.extend(scan_secure_rects_for_pid(pid, &app_name));
        }

        let masked_count = hide_rects.len();
        if !hide_rects.is_empty() {
            black_out(&mut rgb, fw, fh, 3, plan.region, &hide_rects);
        }

        // Dense 256×160 FrameGate luma change detection
        let grid = FrameGate::grid_rgb(&rgb, fw, fh);
        let changed_rect = self
            .frame_gate
            .lock()
            .ok()
            .and_then(|mut g| g.feed(grid, fw, fh));

        let img = image::RgbImage::from_raw(fw, fh, rgb)
            .ok_or_else(|| "capture: failed to assemble RGB image".to_string())?;
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .map_err(|e| format!("jpeg encode failed: {e}"))?;

        let windows_count = match scope {
            CaptureScope::Private { binding, .. } => Some(
                wins_before
                    .iter()
                    .filter(|w| w.owner.pid == binding.pid)
                    .count() as u32,
            ),
            CaptureScope::FullScreen { .. } => Some(wins_before.len() as u32),
        };

        Ok(CapturedFrame {
            seq,
            width: fw,
            height: fh,
            display_id: display.id,
            scale: display.scale,
            region: plan.region,
            jpeg_bytes: jpeg.into_inner(),
            captured_at: chrono::Utc::now().timestamp_millis() as f64 / 1000.0,
            password_windows_masked: masked_count,
            changed: changed_rect.is_some(),
            changed_rect,
            windows_count,
        })
    }

    fn read_elements(
        &self,
        target: Option<TargetBinding>,
        region: [f64; 4],
        frame_size: [u32; 2],
        frame_seq: u32,
    ) -> ElementTable {
        if !unsafe { AXIsProcessTrusted() } {
            return ElementTable::default();
        }
        let wins = self.list_windows();
        let (pid, app_name) = match target {
            Some(b) => {
                let name = wins
                    .iter()
                    .find(|w| w.owner.pid == b.pid)
                    .map(|w| w.exe_name.clone())
                    .unwrap_or_default();
                (b.pid, name)
            }
            None => match wins.first() {
                Some(w) => (w.owner.pid, w.exe_name.clone()),
                None => return ElementTable::default(),
            },
        };
        enable_manual_accessibility_for_pid(pid as i32, &app_name, false);

        let sx = frame_size[0].max(1) as f64 / region[2].max(1.0);
        let sy = frame_size[1].max(1) as f64 / region[3].max(1.0);
        let mut items = Vec::new();
        let mut live_map: HashMap<u32, LiveMacElement> = HashMap::new();
        let mut truncated = false;
        let deadline = Instant::now() + Duration::from_millis(600);

        let app = unsafe { AXUIElementCreateApplication(pid as i32) };
        if !app.is_null() {
            ax_set_timeout(app, AX_MESSAGING_TIMEOUT_S);
            let mut stack: Vec<(AXUIElementRef, usize, Option<String>)> = vec![(app, 0, None)];
            let mut visited = 0usize;
            while let Some((node, depth, dialog_ctx)) = stack.pop() {
                if visited >= 1500 || items.len() >= 180 || Instant::now() >= deadline {
                    truncated = true;
                    unsafe { CFRelease(node) };
                    continue;
                }
                if depth > 16 {
                    unsafe { CFRelease(node) };
                    continue;
                }
                visited += 1;
                ax_set_timeout(node, AX_MESSAGING_TIMEOUT_S);

                let role = ax_string(node, "AXRole").unwrap_or_default();
                let subrole = ax_string(node, "AXSubrole").unwrap_or_default();
                let is_pw = mac_core::is_secure_role(&role, &subrole);
                let normalized_role = if is_pw {
                    "AXSecureTextField"
                } else {
                    role.as_str()
                };

                let next_dialog = if matches!(
                    subrole.as_str(),
                    "AXDialog" | "AXSystemDialog" | "AXSheet"
                ) || role == "AXSheet"
                {
                    ax_string(node, "AXTitle")
                        .or_else(|| ax_string(node, "AXDescription"))
                        .or(dialog_ctx.clone())
                } else {
                    dialog_ctx.clone()
                };

                if crate::elements::is_actionable_role(normalized_role) {
                    if let Some(fr) = ax_frame(node) {
                        let title = ax_string(node, "AXTitle");
                        let label = ax_string(node, "AXDescription");
                        let enabled = ax_bool(node, "AXEnabled");
                        let value = if !is_pw && TEXT_ROLES.contains(&role.as_str()) {
                            ax_string(node, "AXValue").map(|v| v.chars().take(120).collect())
                        } else {
                            None
                        };
                        let n = (items.len() + 1) as u32;
                        let snap = ElementSnapshot {
                            role: role.clone(),
                            name: title.clone().or_else(|| label.clone()).unwrap_or_default(),
                            frame: fr,
                            enabled: enabled.unwrap_or(true),
                            pid: pid as i32,
                        };
                        if let Some(retained) = RetainedAx::retain(node) {
                            live_map.insert(
                                n,
                                LiveMacElement {
                                    handle: retained,
                                    snapshot: snap,
                                },
                            );
                        }
                        items.push(AxElement {
                            n: Some(n),
                            role: normalized_role.to_string(),
                            title,
                            label,
                            value,
                            enabled,
                            pid: Some(pid as i32),
                            dialog: next_dialog.clone(),
                            x: ((fr[0] - region[0]) * sx).round() as i64,
                            y: ((fr[1] - region[1]) * sy).round() as i64,
                            w: (fr[2] * sx).round() as i64,
                            h: (fr[3] * sy).round() as i64,
                            ..Default::default()
                        });
                    }
                }

                if !is_pw {
                    let attr = if depth == 0 { "AXWindows" } else { "AXChildren" };
                    if let Some(children) = ax_copy_attr(node, attr) {
                        let count = unsafe { CFArrayGetCount(children) };
                        for i in (0..count).rev() {
                            let child = unsafe { CFArrayGetValueAtIndex(children, i) };
                            if !child.is_null() {
                                stack.push((
                                    unsafe { CFRetain(child) },
                                    depth + 1,
                                    next_dialog.clone(),
                                ));
                            }
                        }
                        unsafe { CFRelease(children) };
                    }
                }
                unsafe { CFRelease(node) };
            }
            for (node, _, _) in stack {
                unsafe { CFRelease(node) };
            }
        }

        if let Ok(mut st) = self.exec.lock() {
            st.live_elements = live_map;
        }

        ElementTable::from_elements(
            format!("mac-ax-{frame_seq}"),
            frame_seq,
            frame_size[0] as i64,
            frame_size[1] as i64,
            items,
            truncated,
        )
    }

    fn execute_command(
        &self,
        cmd: &Command,
        mode: Mode,
        target: Option<TargetBinding>,
        region: [f64; 4],
        frame_size: [u32; 2],
        element: Option<&AxElement>,
        confirmed: bool,
    ) -> Result<String, String> {
        if mode == Mode::Guide && !cmd.is_guide_allowed() {
            return Err("guide_mode: Guide never acts; point, circle or say instead".into());
        }
        if cmd.verb == "wait" {
            let ms = cmd.int("ms").clamp(0, 10_000) as u64;
            std::thread::sleep(Duration::from_millis(ms));
            return Ok(format!("waited {ms}ms"));
        }
        if cmd.verb == "open" {
            return self.open_target(cmd.str_arg("target").unwrap_or(""), mode, target);
        }
        if mode == Mode::DryRun {
            return Ok(format!("dry-run planned: {}", cmd.raw));
        }
        if mode == Mode::Guide {
            return Ok(format!("guide overlay: {}", cmd.raw));
        }

        // Verify bound Private-mode target is still the same process instance (prevents PID reuse)
        if let Some(b) = target {
            if !target_alive(b) {
                return Err("target_exited: the bound macOS app exited or restarted".into());
            }
        }

        let mut state = self.exec.lock().map_err(|_| "exec lock poisoned")?;
        let pending_select = state.selected_all.take();

        // Guard typing into password fields without explicit confirmation
        if matches!(cmd.verb.as_str(), "type" | "el_type") && !confirmed {
            let elem_pw = element.is_some_and(|e| e.is_password());
            let focused_pw = is_focused_field_secure(target.map(|b| b.pid as i32));
            if elem_pw || focused_pw {
                return Err(
                    "secure_field: refused typing into password field without confirmation".into(),
                );
            }
        }

        // Element commands (`#N`) use the retained live AX handle with drift verification
        if matches!(cmd.verb.as_str(), "el_press" | "el_type" | "el_focus") {
            let el = element.ok_or_else(|| "stale_target: element missing".to_string())?;
            return self.execute_element_cmd(cmd, mode, el, region, frame_size, &mut state);
        }

        if cmd.verb == "release" && cmd.str_arg("key") == Some("all") {
            let evs = state.held.release_events();
            state.post_planned_events(&evs, mode, target.map(|b| b.pid as i32), false)?;
            state.held.clear();
            return Ok("released all".into());
        }

        let app_only = mode == Mode::Background || target.is_some();
        if cmd.verb == "press" {
            let mut full = state.held.keys().to_vec();
            full.extend(cmd.keys_arg());
            if let Some(why) = mac_core::refused_chord(&full, app_only) {
                return Err(why.into());
            }
        }
        if cmd.verb == "type" && mac_core::shortcut_modifier_held(state.held.keys()) {
            return Err(mac_core::MODIFIED_TYPE_REFUSED.into());
        }

        let map = Mapping {
            region,
            frame: frame_size,
        };
        let planned = frame_gate::plan_command(cmd, &map)?;

        if mode == Mode::Background {
            let cursor = planned.iter().find_map(|e| match e {
                PlannedEvent::MouseMove { x, y } => Some(CGPoint { x: *x, y: *y }),
                _ => None,
            });
            let pid = target
                .map(|b| b.pid as i32)
                .or_else(|| cursor.and_then(|pt| self.pid_at_point(pt)))
                .or(state.last_pid)
                .or_else(|| self.list_windows().first().map(|w| w.owner.pid as i32))
                .ok_or_else(|| "no_target_app".to_string())?;
            if !state.held.is_empty() && state.last_pid != Some(pid) {
                state.release_all();
                return Err("target_changed".into());
            }
            state.last_pid = Some(pid);

            // Follow-up `type` after verified `Cmd+A` replaces selection in place
            if let (Some(sel), "type") = (pending_select, cmd.verb.as_str()) {
                return ax_replace_selection(&sel, cmd.str_arg("text").unwrap_or(""), pid);
            }

            let app = unsafe { AXUIElementCreateApplication(pid) };
            if !app.is_null() {
                ax_set_timeout(app, AX_MESSAGING_TIMEOUT_S);
                let ax_res: Option<Result<String, String>> = match cmd.verb.as_str() {
                    "click"
                        if cmd.str_arg("button").unwrap_or("left") == "left"
                            && cmd.int("count").max(1) == 1 =>
                    {
                        cursor
                            .and_then(|pt| ax_element_or_deepest(app, pt))
                            .and_then(|hit| ax_click_node(hit.as_ptr(), &mut state))
                            .map(Ok)
                    }
                    "type" => {
                        let text = cmd.str_arg("text").unwrap_or("");
                        let foc = ax_copy_attr(app, "AXFocusedUIElement")
                            .and_then(RetainedAx::from_owned);
                        let node = foc
                            .as_ref()
                            .filter(|n| ax_is_text(n.as_ptr()))
                            .or_else(|| {
                                state
                                    .last_focused
                                    .as_ref()
                                    .filter(|n| ax_is_text(n.as_ptr()) && ax_pid(n.as_ptr()) == Some(pid))
                            });
                        node.and_then(|n| ax_type_into_node(n.as_ptr(), text)).map(Ok)
                    }
                    "press" => {
                        let keys = cmd.keys_arg();
                        if mac_core::is_select_all(&keys, state.held.is_empty()) {
                            ax_copy_attr(app, "AXFocusedUIElement")
                                .and_then(RetainedAx::from_owned)
                                .filter(|n| ax_is_text(n.as_ptr()) && !ax_is_secure(n.as_ptr()))
                                .map(|n| {
                                    ax_select_all(pid, n.as_ptr()).map(|sel| {
                                        state.selected_all = Some(sel);
                                        "ax-select-all".into()
                                    })
                                })
                        } else if keys.len() == 1 {
                            ax_press_key(&keys[0], app).map(Ok)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                unsafe { CFRelease(app) };
                if let Some(res) = ax_res {
                    return res;
                }
            }

            // Fallback: post tagged CGEvents directly to the target pid (with window fields 91/92)
            state.post_planned_events(&planned, Mode::Background, Some(pid), true)?;
            return Ok(format!("pid-events (pid={pid})"));
        }

        // Drive mode (Full-screen or Private single-app)
        let mut keys_pid: Option<i32> = None;
        if let Some(b) = target {
            let wins = self.list_windows();
            let target_name = wins
                .iter()
                .find(|w| w.owner.pid == b.pid)
                .map(|w| w.exe_name.clone())
                .unwrap_or_else(|| "target app".into());
            let stack: Vec<StackedWindow> = wins
                .iter()
                .map(|w| StackedWindow {
                    x: w.rect[0],
                    y: w.rect[1],
                    w: w.rect[2],
                    h: w.rect[3],
                    is_target: w.owner.pid == b.pid,
                    owner: Some(w.exe_name.clone()),
                })
                .collect();
            for ev in &planned {
                if let PlannedEvent::MouseMove { x, y } = ev {
                    if planned.iter().any(|e| {
                        matches!(
                            e,
                            PlannedEvent::MouseDown { .. } | PlannedEvent::Scroll { .. }
                        )
                    }) {
                        mac_core::check_click_stack(*x, *y, &stack, &target_name)
                            .map_err(|(err, _)| err)?;
                    }
                }
            }
            let has_keys = planned.iter().any(|e| {
                matches!(
                    e,
                    PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. }
                )
            });
            if has_keys {
                let _ = Self::bring_pid_forward(b.pid as i32);
                std::thread::sleep(Duration::from_millis(60));
                keys_pid = Some(b.pid as i32);
            }
        }

        state.post_planned_events(&planned, Mode::Drive, keys_pid, target.is_some())?;
        Ok(if keys_pid.is_some() {
            "pid-events".into()
        } else {
            "hid-events".into()
        })
    }

    fn release_all_inputs(&self) {
        if let Ok(mut st) = self.exec.lock() {
            st.release_all();
        }
    }

    fn drain_user_events(&self) -> Vec<UserEvent> {
        self.monitor
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|m| m.drain()))
            .unwrap_or_default()
    }

    fn ensure_monitor(&self) -> Result<(), String> {
        let mut guard = self.monitor.lock().map_err(|_| "monitor lock poisoned")?;
        if guard.is_none() {
            *guard = Some(MacEventTapMonitor::start()?);
        }
        Ok(())
    }

    fn update_overlay(&self, snapshot: &OverlaySnapshot) {
        if let Ok(mut g) = self.overlay_snapshot.lock() {
            *g = snapshot.clone();
        }
    }

    fn clear_overlay(&self) {
        self.update_overlay(&OverlaySnapshot::default());
    }

    fn copy_image_to_clipboard(&self, png_bytes: &[u8]) -> Result<(), String> {
        let tmp = std::env::temp_dir().join(format!(
            "pi-dive-clip-{}-{}.png",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&tmp, png_bytes).map_err(|e| format!("write clipboard temp png: {e}"))?;
        let script = format!(
            "set the clipboard to (read (POSIX file \"{}\") as «class PNGf»)",
            tmp.to_string_lossy().replace('"', "\\\"")
        );
        let status = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .status()
            .map_err(|e| format!("osascript clipboard failed: {e}"))?;
        let _ = std::fs::remove_file(&tmp);
        if !status.success() {
            return Err("无法写入 macOS 剪贴板图片".into());
        }
        Ok(())
    }

    fn focus_last_external_window(&self) -> Option<String> {
        let front = self.list_windows().into_iter().next()?;
        if Self::bring_pid_forward(front.owner.pid as i32) {
            std::thread::sleep(Duration::from_millis(60));
            return Some(front.exe_name);
        }
        None
    }

    fn diagnose(&self) -> PlatformDiagnostics {
        let screen_ok = unsafe { CGPreflightScreenCaptureAccess() };
        let ax_ok = unsafe { AXIsProcessTrusted() };
        let post_ok = unsafe { CGPreflightPostEventAccess() };
        let secure_input = unsafe { IsSecureEventInputEnabled() };
        let monitor_active = self
            .monitor
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|m| m.is_enabled()))
            .unwrap_or(false);
        let mut problems = Vec::new();
        if !screen_ok {
            problems.push("缺少 macOS 屏幕录制权限".into());
        }
        if !ax_ok {
            problems.push("缺少 macOS 辅助功能权限".into());
        }
        if !post_ok {
            problems.push("缺少 macOS 输入控制权限（辅助功能）".into());
        }
        if secure_input {
            problems.push("检测到 macOS 安全键盘输入已开启（如密码框或终端安全输入）".into());
        }
        PlatformDiagnostics {
            platform: "macos".into(),
            native_supported: true,
            displays: self.displays(),
            frontmost_app: self.frontmost_app(),
            permissions: vec![
                PermissionStatus {
                    name: "屏幕与系统音频录制 (Screen Recording)".into(),
                    granted: screen_ok,
                    required_for: "持续获取屏幕画面".into(),
                    fix_hint: "系统设置 -> 隐私与安全性 -> 屏幕与系统音频录制 -> 勾选本应用并重启".into(),
                },
                PermissionStatus {
                    name: "辅助功能 (Accessibility)".into(),
                    granted: ax_ok && post_ok,
                    required_for: "后台无干扰操控、按钮点击、输入框填写及急停监听".into(),
                    fix_hint: "系统设置 -> 隐私与安全性 -> 辅助功能 -> 勾选本应用".into(),
                },
                PermissionStatus {
                    name: "麦克风 (Microphone)".into(),
                    granted: true,
                    required_for: "按住说话 (⌥Space) 与实时语音模式".into(),
                    fix_hint: "首次使用语音时系统会自动弹窗授权；也可在 系统设置 -> 隐私与安全性 -> 麦克风 中勾选本应用".into(),
                },
            ],
            overlay_supported: false,
            monitor_active,
            problems,
        }
    }
}
