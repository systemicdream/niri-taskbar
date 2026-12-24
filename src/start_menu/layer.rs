//! Just enough of gtk-layer-shell for the start menu.
//!
//! The menu needs the keyboard for its search box, and popups can't take it from a bar that doesn't
//! have it, so the menu has to be a layer surface of its own. Waybar already links to
//! gtk-layer-shell, and both sides have to use the same copy, so the functions are looked up in the
//! running process instead of being linked to.

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    mem,
};

use waybar_cffi::gtk::{
    self,
    ffi::GtkWindow,
    gdk::{self, ffi::GdkMonitor},
    glib::translate::ToGlibPtr,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Edge {
    Left = 0,
    Right = 1,
    Top = 2,
    Bottom = 3,
}

const LAYER_OVERLAY: c_int = 3;
const KEYBOARD_NONE: c_int = 0;
const KEYBOARD_EXCLUSIVE: c_int = 1;

#[derive(Debug, Clone, Copy)]
pub struct LayerShell {
    init_for_window: unsafe extern "C" fn(*mut GtkWindow),
    is_layer_window: unsafe extern "C" fn(*mut GtkWindow) -> c_int,
    set_namespace: unsafe extern "C" fn(*mut GtkWindow, *const c_char),
    set_layer: unsafe extern "C" fn(*mut GtkWindow, c_int),
    set_monitor: unsafe extern "C" fn(*mut GtkWindow, *mut GdkMonitor),
    set_anchor: unsafe extern "C" fn(*mut GtkWindow, c_int, c_int),
    get_anchor: unsafe extern "C" fn(*mut GtkWindow, c_int) -> c_int,
    set_margin: unsafe extern "C" fn(*mut GtkWindow, c_int, c_int),
    set_exclusive_zone: unsafe extern "C" fn(*mut GtkWindow, c_int),
    set_keyboard_mode: unsafe extern "C" fn(*mut GtkWindow, c_int),
}

impl LayerShell {
    /// Finds gtk-layer-shell in the current process.
    pub fn load() -> Option<Self> {
        // SAFETY: each function has the type of the field it's assigned to, as declared in
        // gtk-layer-shell.h.
        unsafe {
            Some(Self {
                init_for_window: symbol(c"gtk_layer_init_for_window")?,
                is_layer_window: symbol(c"gtk_layer_is_layer_window")?,
                set_namespace: symbol(c"gtk_layer_set_namespace")?,
                set_layer: symbol(c"gtk_layer_set_layer")?,
                set_monitor: symbol(c"gtk_layer_set_monitor")?,
                set_anchor: symbol(c"gtk_layer_set_anchor")?,
                get_anchor: symbol(c"gtk_layer_get_anchor")?,
                set_margin: symbol(c"gtk_layer_set_margin")?,
                set_exclusive_zone: symbol(c"gtk_layer_set_exclusive_zone")?,
                set_keyboard_mode: symbol(c"gtk_layer_set_keyboard_mode")?,
            })
        }
    }

    /// Makes an unrealised window into a surface above everything else.
    ///
    /// The surface stays clear of bars, unless it `covers_bars`.
    pub fn init(&self, window: &gtk::Window, namespace: &CStr, keyboard: bool, covers_bars: bool) {
        let window = window.to_glib_none();
        let keyboard = if keyboard {
            KEYBOARD_EXCLUSIVE
        } else {
            KEYBOARD_NONE
        };
        // SAFETY: the window is valid, and the namespace is copied.
        unsafe {
            (self.init_for_window)(window.0);
            (self.set_namespace)(window.0, namespace.as_ptr());
            (self.set_layer)(window.0, LAYER_OVERLAY);
            (self.set_exclusive_zone)(window.0, if covers_bars { -1 } else { 0 });
            (self.set_keyboard_mode)(window.0, keyboard);
        }
    }

    pub fn set_monitor(&self, window: &gtk::Window, monitor: &gdk::Monitor) {
        // SAFETY: both pointers are valid, and gtk-layer-shell doesn't take ownership.
        unsafe { (self.set_monitor)(window.to_glib_none().0, monitor.to_glib_none().0) }
    }

    /// Anchors the window to exactly these edges, each with the given margin.
    pub fn anchor(&self, window: &gtk::Window, edges: &[(Edge, i32)]) {
        let window = window.to_glib_none();
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            let margin = edges.iter().find(|(e, _)| *e == edge).map(|(_, m)| *m);
            // SAFETY: the window is valid.
            unsafe {
                (self.set_anchor)(window.0, edge as c_int, margin.is_some().into());
                (self.set_margin)(window.0, edge as c_int, margin.unwrap_or(0));
            }
        }
    }

    /// Returns whether a window is anchored to an edge.
    pub fn is_anchored(&self, window: &gtk::Window, edge: Edge) -> bool {
        let window = window.to_glib_none();
        // SAFETY: the window is valid, and is known to be a layer surface when it's asked about
        // its anchors.
        unsafe {
            (self.is_layer_window)(window.0) != 0 && (self.get_anchor)(window.0, edge as c_int) != 0
        }
    }
}

/// # Safety
///
/// `T` must be a function pointer type that matches the symbol.
unsafe fn symbol<T: Copy>(name: &CStr) -> Option<T> {
    const { assert!(mem::size_of::<T>() == mem::size_of::<*mut c_void>()) };

    // SAFETY: the name is a valid C string, and the caller has checked the type.
    unsafe {
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if symbol.is_null() {
            None
        } else {
            Some(mem::transmute_copy(&symbol))
        }
    }
}
