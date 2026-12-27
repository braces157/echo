//! Saves pictures of the pill in all of its states, for working on how it looks.

fn main() -> Result<(), String> {
    let folder = std::env::args_os().nth(1).ok_or("Which folder should the pictures go to?")?;
    echo::save_preview(folder.as_ref())
}
