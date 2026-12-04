use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayInfo {
    pub id: [u8; 16],
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_num: u32,
    pub refresh_den: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub primary: bool,
}

/// Derives a deterministic 16-byte display UUID from `host_id` and output connector name.
pub fn stable_display_id(host_id: &[u8; 16], name: &str) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(host_id);
    h.update(name.as_bytes());
    let digest = h.finalize();
    digest[..16].try_into().unwrap()
}

pub fn displays_equal(a: &[DisplayInfo], b: &[DisplayInfo]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            x.id == y.id
                && x.width == y.width
                && x.height == y.height
                && x.origin_x == y.origin_x
                && x.origin_y == y.origin_y
                && x.primary == y.primary
        })
}
