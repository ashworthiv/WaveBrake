//! Link the extra macOS framework Skim calls into directly.
//!
//! `finder.rs` reads the current Finder selection through `SBApplication`
//! (Scripting Bridge). objc2 ships no generated bindings for it, so we reach it
//! via the Objective-C runtime — which still requires the framework to be linked
//! so its classes are registered at load time. objc2's framework crates pull in
//! AppKit / Foundation / AVFoundation, but not ScriptingBridge, so we ask the
//! linker for it explicitly.
fn main() {
    println!("cargo:rustc-link-lib=framework=ScriptingBridge");
}
