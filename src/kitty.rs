//! Pixel bar charts through the kitty graphics protocol (sw.kovidgoyal.net/kitty/graphics-protocol).
//! Raw RGBA is sent base64-encoded in 4096-byte chunks; `c=`/`r=` let the terminal scale a small
//! buffer over a fixed cell box, so payloads stay small without PNG or zlib.

/// kitty, Ghostty and WezTerm speak the protocol. `CCWATER_KITTY=1` forces it on (to try other
/// terminals, e.g. a recent VS Code), `CCWATER_KITTY=0` off.
// shortcut: detection reads env vars only, so SSH sessions and tmux (needs passthrough) fall back
// to text. Upgrade to an `a=q` query on the tty if that matters.
pub fn enabled(var: impl Fn(&str) -> Option<String>) -> bool {
    if let Some(force) = var("CCWATER_KITTY") {
        return force == "1";
    }
    if var("TMUX").is_some() {
        return false;
    }
    let term = var("TERM").unwrap_or_default();
    let program = var("TERM_PROGRAM").unwrap_or_default();
    var("KITTY_WINDOW_ID").is_some()
        || matches!(term.as_str(), "xterm-kitty" | "xterm-ghostty")
        || matches!(program.as_str(), "ghostty" | "WezTerm")
}

/// One bar per value, bottom-aligned, scaled to the largest, as an escape sequence `cols` × `rows`
/// cells big. The cursor does not move (C=1): print `rows` lines after it.
pub fn chart(values: &[f64], rgb: [u8; 3], cols: usize, rows: usize) -> String {
    let (px, w, h) = columns(values, 16 * rows, rgb);
    image(&px, w, h, cols, rows)
}

fn columns(values: &[f64], h: usize, [r, g, b]: [u8; 3]) -> (Vec<u8>, usize, usize) {
    // gaps only while bars are wide enough to show them; past that they would alias when scaled
    let (bar, step) = if values.len() <= 80 { (3, 4) } else { (1, 1) };
    let w = values.len() * step;
    let max = values.iter().copied().fold(0.0, f64::max);
    let mut px = vec![0u8; w * h * 4];
    for (i, &v) in values.iter().enumerate() {
        if !(max > 0.0 && v > 0.0) {
            continue;
        }
        let height = ((v / max) * h as f64).round().max(1.0) as usize;
        for y in h - height..h {
            for x in i * step..i * step + bar {
                let o = (y * w + x) * 4;
                px[o..o + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
    }
    (px, w, h)
}

fn image(rgba: &[u8], w: usize, h: usize, cols: usize, rows: usize) -> String {
    let data = base64(rgba);
    let chunks: Vec<&[u8]> = data.as_bytes().chunks(4096).collect();
    let mut out = String::new();
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        let chunk = String::from_utf8_lossy(chunk);
        // q=2: no replies, which would otherwise land on stdin as garbage
        let keys = if i == 0 { format!("a=T,q=2,C=1,f=32,s={w},v={h},c={cols},r={rows},m={more}") } else { format!("m={more}") };
        out.push_str(&format!("\x1b_G{keys};{chunk}\x1b\\"));
    }
    out
}

fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let byte = |i: usize| u32::from(c.get(i).copied().unwrap_or(0));
        let n = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            s.push(if i <= c.len() { ABC[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        for (input, want) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(input.as_bytes()), want);
        }
    }

    #[test]
    fn image_chunks_at_4096_and_only_the_first_carries_the_header() {
        let out = image(&[0; 6000], 50, 30, 10, 2); // 8000 base64 bytes: two chunks
        let parts: Vec<&str> = out.split("\x1b\\").filter(|p| !p.is_empty()).collect();
        assert_eq!(parts.len(), 2);
        assert!(parts[0].starts_with("\x1b_Ga=T,q=2,C=1,f=32,s=50,v=30,c=10,r=2,m=1;"));
        assert!(parts[1].starts_with("\x1b_Gm=0;"));
    }

    #[test]
    fn columns_scale_to_the_largest_and_keep_small_values_visible() {
        let (px, w, h) = columns(&[4.0, 0.0, 0.01], 4, [1, 2, 3]);
        assert_eq!((w, h), (12, 4));
        let lit = |x: usize, y: usize| px[(y * w + x) * 4 + 3] == 255;
        assert!((0..4).all(|y| lit(0, y)) && !lit(3, 3)); // full bar, then a gap column
        assert!((0..4).all(|y| !lit(4, y))); // zero draws nothing
        assert!(lit(8, 3) && !lit(8, 2)); // tiny value still gets one pixel
    }

    #[test]
    fn detection_follows_env_and_the_override() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(key, _)| *key == k).map(|(_, v)| v.to_string())
        };
        assert!(enabled(env(&[("TERM", "xterm-kitty")])));
        assert!(enabled(env(&[("TERM_PROGRAM", "ghostty")])));
        assert!(!enabled(env(&[("TERM_PROGRAM", "vscode")])));
        assert!(!enabled(env(&[("TERM", "xterm-kitty"), ("TMUX", "/tmp/x")])));
        assert!(enabled(env(&[("TERM_PROGRAM", "vscode"), ("CCWATER_KITTY", "1")])));
        assert!(!enabled(env(&[("KITTY_WINDOW_ID", "1"), ("CCWATER_KITTY", "0")])));
    }
}
