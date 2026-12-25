//! Writes the Guest Additions CD in the folder given.

fn main() {
    let dir = std::env::args_os().nth(1).expect("give a folder");
    let path = cardbox_additions::write_image(dir.as_ref()).unwrap();
    println!("{}", path.display());
}
