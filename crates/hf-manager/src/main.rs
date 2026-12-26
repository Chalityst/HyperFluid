//! HyperFluid Manager: a window to make, set up, start and stop Android
//! instances. Each runs as an `hf.exe` of its own (from beside this
//! program), with its own files, name, memory, graphics card and screen.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod config;
#[cfg(windows)]
mod logo;
#[cfg(windows)]
mod ui;
#[cfg(windows)]
mod win;

#[cfg(windows)]
fn main() {
    ui::main();
}

#[cfg(not(windows))]
fn main() {
    // (Uses what is only shown on Windows, so far.)
    let h = config::Home::find();
    println!("The manager needs Windows. {} instances in {}.", h.instances().len(), h.0.display());
}
