//! ainitShot: a small program for one person that replaces Lightshot. It waits in the
//! background for the hotkey, freezes the screen, lets the user select a part of it and draw on
//! it, and then copies it, saves it or asks Google's AI about it. What the program
//! should do is described in docs/en/requirements.md.

// Release builds run without a console window; debug builds keep one for messages.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod annotation;
#[cfg(test)]
mod areas;
mod blocks;
mod card;
mod chime;
mod clicks;
mod color;
#[cfg(test)]
mod contracts;
mod draw;
mod finder;
mod geometry;
mod gif;
mod icons;
mod image;
mod magic;
mod mask;
mod privacy;
mod query;
mod runtime;
mod selection;
mod settings;
mod site;
mod text;
mod toolbar;
mod update;
mod win;

fn main() {
    // A recording runs in a process of its own: the program started again for it.
    if std::env::args().nth(1).as_deref() == Some(win::recorder::ARGUMENT) {
        win::recorder::serve();
    }
    if let Err(error) = win::app::run() {
        win::app::report(&error.to_string());
        std::process::exit(1);
    }
}
