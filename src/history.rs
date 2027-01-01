use std::collections::VecDeque;
use std::sync::Arc;

pub const MAX_ENTRIES: usize = 20;
pub const MAX_TEXT_BYTES: usize = 256 * 1024;
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
pub const PREVIEW_CHARS: usize = 160;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EntryKind {
    #[default]
    Text,
    Image,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CaptureState {
    #[default]
    Starting,
    Active,
    Paused,
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryMeta {
    pub id: u64,
    pub kind: EntryKind,
    pub preview: String,
    pub bytes: usize,
    pub thumbnail: Option<Arc<[u8]>>,
    pub thumbnail_size: Option<(u32, u32)>,
    pub image_size: Option<(u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryData {
    pub kind: EntryKind,
    pub mime: String,
    pub body: Arc<[u8]>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub capture: CaptureState,
    pub entries: Arc<[EntryMeta]>,
    pub revision: u64,
    pub toggle: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    id: u64,
    kind: EntryKind,
    mime: String,
    body: Arc<[u8]>,
    preview: String,
    thumbnail: Option<Arc<[u8]>>,
    thumbnail_size: Option<(u32, u32)>,
    image_size: Option<(u32, u32)>,
}

impl Entry {
    fn memory_bytes(&self) -> usize {
        self.body.len() + self.thumbnail.as_ref().map_or(0, |png| png.len())
    }
}

#[derive(Default)]
pub struct History {
    entries: VecDeque<Entry>,
    next_id: u64,
    total_bytes: usize,
    private: bool,
}

impl History {
    pub fn private(&self) -> bool {
        self.private
    }

    pub fn set_private(&mut self, private: bool) {
        self.private = private;
    }

    pub fn add_text(&mut self, text: String) -> Option<u64> {
        if self.private || text.trim().is_empty() || text.len() > MAX_TEXT_BYTES {
            return None;
        }

        let preview = make_preview(&text);
        self.push_entry(Entry {
            id: 0,
            kind: EntryKind::Text,
            mime: "text/plain;charset=utf-8".to_owned(),
            body: Arc::from(text.into_bytes()),
            preview,
            thumbnail: None,
            thumbnail_size: None,
            image_size: None,
        })
    }

    pub fn add_image(
        &mut self,
        mime: String,
        body: Vec<u8>,
        thumbnail: Option<(Vec<u8>, (u32, u32))>,
        image_size: Option<(u32, u32)>,
    ) -> Option<u64> {
        if self.private || body.is_empty() || body.len() > MAX_IMAGE_BYTES {
            return None;
        }

        let preview = make_image_preview(&mime, body.len(), image_size);
        let (thumbnail, thumbnail_size) = match thumbnail {
            Some((rgba, size)) => (Some(Arc::from(rgba)), Some(size)),
            None => (None, None),
        };
        self.push_entry(Entry {
            id: 0,
            kind: EntryKind::Image,
            mime,
            body: Arc::from(body),
            preview,
            thumbnail,
            thumbnail_size,
            image_size,
        })
    }

    fn push_entry(&mut self, mut entry: Entry) -> Option<u64> {
        if self.private {
            return None;
        }

        if let Some(position) = self
            .entries
            .iter()
            .position(|existing| existing.kind == entry.kind && existing.body == entry.body)
            && let Some(existing) = self.entries.remove(position)
        {
            self.total_bytes = self.total_bytes.saturating_sub(existing.memory_bytes());
            entry.id = existing.id;
            let id = entry.id;
            self.total_bytes += entry.memory_bytes();
            self.entries.push_front(entry);
            while self.entries.len() > MAX_ENTRIES || self.total_bytes > MAX_TOTAL_BYTES {
                let Some(old) = self.entries.pop_back() else {
                    break;
                };
                self.total_bytes = self.total_bytes.saturating_sub(old.memory_bytes());
            }
            return Some(id);
        }

        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        entry.id = id;
        self.total_bytes += entry.memory_bytes();
        self.entries.push_front(entry);

        while self.entries.len() > MAX_ENTRIES || self.total_bytes > MAX_TOTAL_BYTES {
            let Some(old) = self.entries.pop_back() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(old.memory_bytes());
        }

        Some(id)
    }

    pub fn delete(&mut self, id: u64) -> bool {
        let Some(position) = self.entries.iter().position(|entry| entry.id == id) else {
            return false;
        };
        let Some(entry) = self.entries.remove(position) else {
            return false;
        };
        self.total_bytes = self.total_bytes.saturating_sub(entry.memory_bytes());
        true
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    pub fn use_entry(&mut self, id: u64) -> Option<EntryData> {
        let position = self.entries.iter().position(|entry| entry.id == id)?;
        let entry = self.entries.remove(position)?;
        let data = EntryData {
            kind: entry.kind,
            mime: entry.mime.clone(),
            body: Arc::clone(&entry.body),
        };
        self.entries.push_front(entry);
        Some(data)
    }

    pub fn snapshot(&self) -> Arc<[EntryMeta]> {
        self.entries
            .iter()
            .map(|entry| EntryMeta {
                id: entry.id,
                kind: entry.kind,
                preview: entry.preview.clone(),
                bytes: entry.body.len(),
                thumbnail: entry.thumbnail.clone(),
                thumbnail_size: entry.thumbnail_size,
                image_size: entry.image_size,
            })
            .collect::<Vec<_>>()
            .into()
    }
}

fn make_preview(text: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;

    for ch in text.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }

        if count >= PREVIEW_CHARS {
            truncated = true;
            break;
        }

        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
            if count >= PREVIEW_CHARS {
                truncated = true;
                break;
            }
        }

        out.push(ch);
        count += 1;
    }

    if truncated {
        out.push_str("...");
    }
    out
}

fn make_image_preview(mime: &str, bytes: usize, size: Option<(u32, u32)>) -> String {
    let kind = if mime.eq_ignore_ascii_case("image/png") {
        "PNG"
    } else if mime.eq_ignore_ascii_case("image/jpeg") {
        "JPEG"
    } else if mime.eq_ignore_ascii_case("image/bmp") {
        "BMP"
    } else if mime.eq_ignore_ascii_case("image/gif") {
        "GIF"
    } else {
        "Image"
    };

    let bytes = format_bytes(bytes);
    match size {
        Some((width, height)) => format!("{kind} {width} x {height} - {bytes}"),
        None => format!("{kind} - {bytes}"),
    }
}

fn format_bytes(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;

    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adding_text_moves_duplicates_to_the_top() {
        let mut history = History::default();
        let first = history.add_text("one".into()).unwrap();
        let second = history.add_text("two".into()).unwrap();

        let again = history.add_text("one".into()).unwrap();

        assert_eq!(again, first);
        let entries = history.snapshot();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, first);
        assert_eq!(entries[0].preview, "one");
        assert_eq!(entries[1].id, second);
    }

    #[test]
    fn private_mode_blocks_text_and_images() {
        let mut history = History::default();
        history.set_private(true);

        assert!(history.add_text("secret".into()).is_none());
        assert!(
            history
                .add_image("image/png".into(), vec![1, 2, 3], None, None)
                .is_none()
        );
        assert!(history.snapshot().is_empty());
    }

    #[test]
    fn empty_and_oversized_text_entries_are_refused() {
        let mut history = History::default();

        assert!(history.add_text("   \n\t".into()).is_none());
        assert!(history.add_text("x".repeat(MAX_TEXT_BYTES + 1)).is_none());
        assert!(history.snapshot().is_empty());
    }

    #[test]
    fn oversized_images_are_refused() {
        let mut history = History::default();

        assert!(
            history
                .add_image("image/png".into(), Vec::new(), None, None)
                .is_none()
        );
        assert!(
            history
                .add_image("image/png".into(), vec![0; MAX_IMAGE_BYTES + 1], None, None)
                .is_none()
        );
        assert!(history.snapshot().is_empty());
    }

    #[test]
    fn images_are_deduped_and_returned_for_use() {
        let mut history = History::default();
        let bytes = vec![1, 2, 3, 4];
        let id = history
            .add_image(
                "image/png".into(),
                bytes.clone(),
                Some((vec![9, 9], (1, 1))),
                Some((100, 50)),
            )
            .unwrap();

        let entries = history.snapshot();
        assert_eq!(entries[0].kind, EntryKind::Image);
        assert_eq!(entries[0].preview, "PNG 100 x 50 - 4 B");
        assert_eq!(entries[0].image_size, Some((100, 50)));
        assert_eq!(entries[0].thumbnail.as_deref(), Some(&[9, 9][..]));
        assert_eq!(entries[0].thumbnail_size, Some((1, 1)));

        let data = history.use_entry(id).unwrap();
        assert_eq!(data.kind, EntryKind::Image);
        assert_eq!(data.mime, "image/png");
        assert_eq!(data.body.as_ref(), bytes.as_slice());

        let again = history
            .add_image("image/png".into(), bytes, None, None)
            .unwrap();
        assert_eq!(again, id);
        assert_eq!(history.snapshot().len(), 1);
    }

    #[test]
    fn entry_count_is_capped_and_oldest_is_evicted() {
        let mut history = History::default();

        for index in 0..(MAX_ENTRIES + 5) {
            history.add_text(format!("entry-{index}")).unwrap();
        }

        let entries = history.snapshot();
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(entries[0].preview, format!("entry-{}", MAX_ENTRIES + 4));
        assert!(entries.iter().all(|entry| entry.preview != "entry-0"));
    }

    #[test]
    fn total_size_is_capped_and_oldest_is_evicted() {
        let mut history = History::default();
        let mut image = vec![7u8; 12 * 1024 * 1024];

        for index in 0..3 {
            image[0] = index;
            history
                .add_image("image/png".into(), image.clone(), None, Some((1, 1)))
                .unwrap();
        }

        let snapshot = history.snapshot();
        assert_eq!(snapshot.len(), 2);
        let total: usize = snapshot.iter().map(|entry| entry.bytes).sum();
        assert!(total <= MAX_TOTAL_BYTES);
        assert_eq!(snapshot[0].id, 2);
    }

    #[test]
    fn delete_and_clear_remove_entries() {
        let mut history = History::default();
        let id = history.add_text("one".into()).unwrap();
        history.add_text("two".into()).unwrap();

        assert!(history.delete(id));
        assert!(!history.delete(id));
        assert_eq!(history.snapshot().len(), 1);

        history.clear();
        assert!(history.snapshot().is_empty());
    }

    #[test]
    fn using_an_entry_moves_it_to_the_top_and_returns_full_content() {
        let mut history = History::default();
        let first = history.add_text("first".into()).unwrap();
        history.add_text("second".into()).unwrap();

        let data = history.use_entry(first).unwrap();
        assert_eq!(data.kind, EntryKind::Text);
        assert_eq!(data.body.as_ref(), b"first");
        assert_eq!(history.snapshot()[0].id, first);
        assert!(history.use_entry(999).is_none());
    }

    #[test]
    fn preview_strips_control_characters_and_collapses_whitespace() {
        let mut history = History::default();
        history
            .add_text("  red\u{1b}[31m\ttext\n\nline  ".into())
            .unwrap();

        assert_eq!(history.snapshot()[0].preview, "red [31m text line");
    }

    #[test]
    fn preview_truncates_at_character_boundaries() {
        let mut history = History::default();
        history.add_text("á".repeat(PREVIEW_CHARS + 20)).unwrap();

        let preview = history.snapshot()[0].preview.clone();
        assert!(preview.ends_with("..."));
        assert_eq!(preview.trim_end_matches('.').chars().count(), PREVIEW_CHARS);
    }

    #[test]
    fn image_previews_show_kind_dimensions_and_size() {
        assert_eq!(
            make_image_preview("image/png", 1536, Some((2880, 1800))),
            "PNG 2880 x 1800 - 1.5 KB"
        );
        assert_eq!(
            make_image_preview("image/webp", 2048, None),
            "Image - 2.0 KB"
        );
        assert_eq!(
            make_image_preview("image/jpeg", 2 * 1024 * 1024, Some((10, 20))),
            "JPEG 10 x 20 - 2.0 MB"
        );
    }
}
