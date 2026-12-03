// One-off recovery: run once with the app closed. The 0.3.0 move bug filed moved files under a
// version the server no longer accepts, and every later delete was refused with it. Dropping the
// baseline makes the next start bind the folder again from the server listing.
fn main() -> Result<(), String> {
    let folder = std::env::args().nth(1).ok_or("usage: recover_move <sync folder>")?;
    nodrive_lib::sync::recover::forget_baseline(&folder)
}
