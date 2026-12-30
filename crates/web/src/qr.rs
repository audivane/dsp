//! QR codes for pairing links: an SVG for the Devices page and half blocks
//! for the terminal.

use qrcodegen::{QrCode, QrCodeEcc, QrSegment, Version};

/// The link in upper case, so it fits the alphanumeric mode (a smaller
/// code): `HTTP://192.168.1.20:7380/P/483921`.
pub fn link_text(url: &str) -> String {
    url.to_ascii_uppercase()
}

pub fn encode(text: &str) -> Option<QrCode> {
    let segs = QrSegment::make_segments(text);
    QrCode::encode_segments_advanced(
        &segs,
        QrCodeEcc::Low,
        Version::MIN,
        Version::MAX,
        None,
        true,
    )
    .ok()
}

/// Dark modules as one path, black on white, with a 4-module quiet zone.
pub fn svg(qr: &QrCode) -> String {
    let border = 4;
    let size = qr.size();
    let dim = size + border * 2;
    let mut path = String::new();
    for y in 0..size {
        for x in 0..size {
            if qr.get_module(x, y) {
                path.push_str(&format!("M{},{}h1v1h-1z", x + border, y + border));
            }
        }
    }
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {dim} {dim}\" shape-rendering=\"crispEdges\">\
         <rect width=\"100%\" height=\"100%\" fill=\"#fff\"/><path d=\"{path}\" fill=\"#000\"/></svg>"
    )
}

/// Half blocks with a 2-module quiet zone, two module rows per line. By
/// default the light modules are drawn (for a dark terminal); `invert`
/// draws the dark ones (for a light terminal).
pub fn terminal(qr: &QrCode, invert: bool) -> String {
    let border = 2;
    let size = qr.size();
    let dim = size + border * 2;
    // Whether the cell at (x, y) is drawn. Outside the code (the odd last
    // row) nothing is drawn.
    let drawn = |x: i32, y: i32| -> bool {
        if y >= dim {
            return false;
        }
        let (mx, my) = (x - border, y - border);
        let dark = (0..size).contains(&mx) && (0..size).contains(&my) && qr.get_module(mx, my);
        dark == invert
    };
    let mut out = String::new();
    let mut y = 0;
    while y < dim {
        for x in 0..dim {
            out.push(match (drawn(x, y), drawn(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push('\n');
        y += 2;
    }
    out
}
