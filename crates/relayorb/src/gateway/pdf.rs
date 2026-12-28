//! How many pages a PDF has, which decides what reading it can cost.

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
    (most > 0).then_some(most)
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
    }
}
