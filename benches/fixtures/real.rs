//! Pinned real-world fixtures; provenance and licenses live beside the files.

pub fn font() -> &'static [u8] {
    include_bytes!("real/ShareTechMono-Regular.ttf")
}

pub fn css() -> &'static [u8] {
    include_bytes!("real/bootstrap-grid.min.css")
}

pub fn json() -> &'static [u8] {
    include_bytes!("real/cars.json")
}

pub fn html() -> &'static [u8] {
    include_bytes!("real/pg11-images.html")
}
