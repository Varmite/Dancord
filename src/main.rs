#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // no console window in release

// The app is the library (src/lib.rs), so Android can load the same code as a .so; this is the desktop's entry.
fn main() -> eframe::Result {
    dancord::main()
}
