//! How many pages a PDF has, which decides what reading it can cost.

/// No provider takes a file with nearly as many.
const MOST_PAGES: u64 = 100_000;
const MOST_INFLATED: usize = 32 * 1024 * 1024;

/// The number of pages, or nothing if the file doesn't say it in a way that's read here.
pub fn pages(file: &[u8]) -> Option<u64> {
    let start = &file[..file.len().min(1_024)];
    find(start, b"%PDF-")?;
    let mut most = count(file);
    // Newer files keep their page tree in compressed streams of objects.
    let (mut at, mut room) = (0, MOST_INFLATED);
    while let Some(found) = find(&file[at..], b"/ObjStm") {
        at += found + 7;
        let Some(begin) = find(&file[at..], b"stream") else {
            break;
        };
        let begin = at + begin + 6;
        let body = file[begin..].strip_prefix(b"\r").unwrap_or(&file[begin..]);
        let body = body.strip_prefix(b"\n").unwrap_or(body);
        let text = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(body, room);
        // Whatever can't be read could have any number of pages.
        let text = text.ok()?;
        room -= text.len();
        most = most.max(count(&text));
        at = begin;
    }
    (1..=MOST_PAGES).contains(&most).then_some(most)
}

/// The most characters that the pages can show, or nothing if that can't be told.
pub fn text(file: &[u8]) -> Option<u64> {
    if find(file, b"/Encrypt").is_some() {
        return None;
    }
    let (mut at, mut room, mut most) = (0, MOST_INFLATED, 0);
    while let Some(found) = find(&file[at..], b"stream") {
        let (before, begin) = (&file[at..at + found], at + found + 6);
        at = begin;
        if before.ends_with(b"end") {
            continue;
        }
        let start = before.windows(3).rposition(|word| word == b"obj");
        let about = &before[start.unwrap_or(0)..];
        let is = |word: &[u8]| find(about, word).is_some();
        // Pictures, fonts and color tables show nothing by themselves.
        if [
            &b"/Image"[..],
            b"/Length1",
            b"/FontFile",
            b"Type1C",
            b"FontType0C",
            b"/OpenType",
        ]
        .iter()
        .any(|kind| is(kind))
        {
            continue;
        }
        let body = file[begin..].strip_prefix(b"\r").unwrap_or(&file[begin..]);
        let body = body.strip_prefix(b"\n").unwrap_or(body);
        if is(b"/FlateDecode") || is(b"/Fl ") || is(b"/Fl/") || is(b"/Fl>") {
            let text = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(body, room).ok()?;
            room -= text.len();
            most += shown(&text);
        } else if is(b"/Filter") {
            return None;
        } else {
            let end = find(body, b"endstream").unwrap_or(body.len());
            most += shown(&body[..end]);
        }
    }
    Some(most)
}

/// The bytes inside the strings of a page's content.
fn shown(content: &[u8]) -> u64 {
    if find(content, b"BT").is_none() {
        return 0;
    }
    let (mut depth, mut in_hex, mut count, mut digits) = (0_u32, false, 0_u64, 0_u64);
    let mut bytes = content.iter();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' if depth > 0 => {
                bytes.next();
                count += 1;
            }
            b'(' if !in_hex => {
                count += u64::from(depth > 0);
                depth += 1;
            }
            b')' if depth > 0 => {
                depth -= 1;
                count += u64::from(depth > 0);
            }
            _ if depth > 0 => count += 1,
            b'<' => in_hex = true,
            b'>' => in_hex = false,
            _ if in_hex => digits += 1,
            _ => {}
        }
    }
    count + digits.div_ceil(2)
}

fn find(text: &[u8], word: &[u8]) -> Option<usize> {
    text.windows(word.len()).position(|part| part == word)
}

/// The largest count of a page tree, or the pages themselves if there are more.
fn count(text: &[u8]) -> u64 {
    let after = |word: &'static [u8]| {
        let mut at = 0;
        std::iter::from_fn(move || {
            at += find(&text[at..], word)? + word.len();
            Some(text[at..].trim_ascii_start())
        })
    };
    let counts = after(b"/Count").filter_map(|rest| {
        let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
        std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()
    });
    let single = after(b"/Type").filter(|rest| {
        rest.strip_prefix(b"/Page")
            .is_some_and(|rest| !rest.first().is_some_and(u8::is_ascii_alphanumeric))
    });
    let single = single.count() as u64;
    counts.max().unwrap_or(0).max(single)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A file with this many pages.
    pub fn file(pages: u32) -> Vec<u8> {
        format!("%PDF-1.4\n1 0 obj <</Type /Pages /Count {pages}>> endobj").into_bytes()
    }

    #[test]
    fn pages_are_counted_in_old_and_new_files() {
        assert_eq!(pages(&file(12)), Some(12));
        let single = b"%PDF-1.4 <</Type/Page>> <</Type /Page /Parent 1>> <</Type/Pages>>";
        assert_eq!(pages(single), Some(2));
        let tree = b"1 0 <</Type/Pages/Count 7/Kids[]>>";
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(tree, 6);
        let mut new = b"%PDF-1.7\n5 0 obj <</Type/ObjStm/N 1>>\nstream\r\n".to_vec();
        new.extend(&packed);
        new.extend(b"\nendstream");
        assert_eq!(pages(&new), Some(7));
        let mut broken = b"%PDF-1.7 /Count 1 /ObjStm stream\n".to_vec();
        broken.extend([1, 2, 3]);
        assert_eq!(pages(&broken), None);
        assert_eq!(pages(b"hello /Count 3"), None);
        assert_eq!(pages(b"%PDF-1.4"), None);
        assert_eq!(pages(b"%PDF-1.4 /Count 1314002104834455"), None);
    }

    #[test]
    fn text_on_a_page_is_measured() {
        let page = format!("BT (a\\)b) Tj [({})] TJ <414243> Tj ET", "x".repeat(20_000));
        let plain = format!("%PDF-1.4 1 0 obj <<>>\nstream\n{page}\nendstream endobj");
        assert_eq!(text(plain.as_bytes()), Some(20_006));
        let packed = |about: &str| {
            let mut file = format!("%PDF-1.4 1 0 obj <<{about}>>\nstream\r\n").into_bytes();
            file.extend(miniz_oxide::deflate::compress_to_vec_zlib(
                page.as_bytes(),
                6,
            ));
            file.extend(b"\nendstream endobj");
            file
        };
        assert_eq!(text(&packed("/Filter/FlateDecode")), Some(20_006));
        assert_eq!(text(&packed("/Filter/FlateDecode/Subtype/Image")), Some(0));
        assert_eq!(text(&packed("/Filter/LZWDecode")), None);
        assert_eq!(text(b"%PDF-1.4 /Encrypt 5 0 R"), None);
    }
}
