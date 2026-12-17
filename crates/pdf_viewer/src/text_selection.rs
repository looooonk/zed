use std::ops::Range;

use crate::pdfium_worker::{PageChar, PageFraction, PageSize};

/// A caret position in the text of a document: before the character `char_index` of a
/// page, or at the end of the page when `char_index` is past its last character.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPosition {
    pub page_index: usize,
    pub char_index: u32,
}

impl TextPosition {
    pub fn new(page_index: usize, char_index: usize) -> Self {
        Self {
            page_index,
            char_index: u32::try_from(char_index).unwrap_or(u32::MAX),
        }
    }

    pub fn page_end(page_index: usize) -> Self {
        Self {
            page_index,
            char_index: u32::MAX,
        }
    }
}

/// The characters of a page between two positions, `start` being the earlier one.
pub fn page_char_range(
    start: TextPosition,
    end: TextPosition,
    page_index: usize,
    char_count: usize,
) -> Option<Range<usize>> {
    if page_index < start.page_index || page_index > end.page_index {
        return None;
    }
    let first = if page_index == start.page_index {
        (start.char_index as usize).min(char_count)
    } else {
        0
    };
    let last = if page_index == end.page_index {
        (end.char_index as usize).min(char_count)
    } else {
        char_count
    };
    (first < last).then_some(first..last)
}

pub struct CharHit {
    /// The character nearest to the point.
    pub char_index: usize,
    /// The caret position closest to the point: before or after that character.
    pub caret: usize,
}

/// A rectangle in units of the page's height, so that distances along both axes are
/// comparable.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl Rect {
    fn width(&self) -> f32 {
        self.right - self.left
    }

    fn height(&self) -> f32 {
        self.bottom - self.top
    }

    fn center(&self) -> (f32, f32) {
        (
            (self.left + self.right) / 2.0,
            (self.top + self.bottom) / 2.0,
        )
    }

    fn horizontal_overlap(&self, other: &Rect) -> f32 {
        self.right.min(other.right) - self.left.max(other.left)
    }

    fn vertical_overlap(&self, other: &Rect) -> f32 {
        self.bottom.min(other.bottom) - self.top.max(other.top)
    }

    fn transposed(&self) -> Rect {
        Rect {
            left: self.top,
            top: self.left,
            right: self.bottom,
            bottom: self.right,
        }
    }

    fn union(&self, other: &Rect) -> Rect {
        Rect {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

/// The characters of a page with where they are drawn, for selecting text.
pub struct PageChars {
    pub chars: Vec<PageChar>,
    /// The bounds of every line of text, where the pointer shows a text cursor.
    pub lines: Vec<PageFraction>,
    /// The characters of every line of text, in order. Characters without bounds, such as
    /// the spaces and line breaks PDFium inserts, belong to the line before them.
    line_ranges: Vec<Range<usize>>,
    /// The page's width divided by its height.
    aspect: f32,
}

impl PageChars {
    pub fn new(chars: Vec<PageChar>, page_size: PageSize) -> Self {
        let aspect = if page_size.height > 0.0 && page_size.width > 0.0 {
            page_size.width / page_size.height
        } else {
            1.0
        };
        let mut page_chars = Self {
            chars,
            lines: Vec::new(),
            line_ranges: Vec::new(),
            aspect,
        };
        let (line_ranges, line_rects): (Vec<_>, Vec<_>) = page_chars
            .group_lines(0..page_chars.chars.len())
            .into_iter()
            .unzip();
        page_chars.lines = page_chars.highlight_rects(line_rects);
        page_chars.line_ranges = line_ranges;
        page_chars
    }

    fn rect(&self, char_index: usize) -> Option<Rect> {
        let bounds = self.chars.get(char_index)?.bounds?;
        Some(Rect {
            left: bounds.left * self.aspect,
            top: bounds.top,
            right: bounds.right * self.aspect,
            bottom: bounds.bottom,
        })
    }

    fn to_fraction(&self, rect: Rect) -> PageFraction {
        PageFraction {
            left: rect.left / self.aspect,
            top: rect.top,
            right: rect.right / self.aspect,
            bottom: rect.bottom,
        }
    }

    /// Finds the character nearest to a point given in fractions of the page. Distances
    /// across lines count more than distances along them, so that a point beside a line
    /// selects from that line.
    pub fn hit_test(&self, fraction_x: f32, fraction_y: f32) -> Option<CharHit> {
        const ACROSS_LINE_WEIGHT: f32 = 4.0;
        let x = fraction_x * self.aspect;
        let y = fraction_y;
        let mut best: Option<(usize, f32, f32)> = None;
        for char_index in 0..self.chars.len() {
            let Some(rect) = self.rect(char_index) else {
                continue;
            };
            let dx = (rect.left - x).max(x - rect.right).max(0.0);
            let dy = (rect.top - y).max(y - rect.bottom).max(0.0);
            let distance = if self.is_vertical(char_index) {
                dy + ACROSS_LINE_WEIGHT * dx
            } else {
                dx + ACROSS_LINE_WEIGHT * dy
            };
            // Boxes can overlap (e.g. kerned pairs); the nearest center decides between them.
            let (center_x, center_y) = rect.center();
            let center_distance = (center_x - x).abs() + (center_y - y).abs();
            if best.is_none_or(|(_, best_distance, best_center_distance)| {
                distance < best_distance
                    || (distance == best_distance && center_distance < best_center_distance)
            }) {
                best = Some((char_index, distance, center_distance));
            }
        }
        let (char_index, _, _) = best?;
        let rect = self.rect(char_index)?;
        let (center_x, center_y) = rect.center();
        let after = if self.is_vertical(char_index) {
            y > center_y
        } else {
            x > center_x
        };
        Some(CharHit {
            char_index,
            caret: if after { char_index + 1 } else { char_index },
        })
    }

    /// Whether the line of text through a character runs down the page, as on a page
    /// rotated by 90 degrees. Judged by where its neighbors are.
    fn is_vertical(&self, char_index: usize) -> bool {
        let Some(rect) = self.rect(char_index) else {
            return false;
        };
        let neighbor = (char_index + 1..self.chars.len().min(char_index + 3))
            .chain(char_index.saturating_sub(2)..char_index)
            .find_map(|index| self.rect(index));
        let Some(neighbor) = neighbor else {
            return false;
        };
        let (x, y) = rect.center();
        let (neighbor_x, neighbor_y) = neighbor.center();
        (neighbor_y - y).abs() > (neighbor_x - x).abs() && rect.horizontal_overlap(&neighbor) > 0.0
    }

    /// The word containing a character, or just the character if it isn't part of a word.
    pub fn word_range(&self, char_index: usize) -> Range<usize> {
        let is_word_char = |index: usize| {
            self.chars
                .get(index)
                .and_then(|character| char::from_u32(character.unicode))
                .is_some_and(|character| character.is_alphanumeric() || character == '_')
                || self
                    .chars
                    .get(index)
                    .is_some_and(|character| (0xfb00..=0xfb06).contains(&character.unicode))
        };
        if !is_word_char(char_index) {
            return char_index..(char_index + 1).min(self.chars.len());
        }
        let mut start = char_index;
        while start > 0 && is_word_char(start - 1) {
            start -= 1;
        }
        let mut end = char_index + 1;
        while end < self.chars.len() && is_word_char(end) {
            end += 1;
        }
        start..end
    }

    /// The line of text containing a character, as laid out on the page, without the line
    /// break that ends it.
    pub fn line_range(&self, char_index: usize) -> Range<usize> {
        let Some(line) = self.line_containing(char_index) else {
            return char_index..char_index;
        };
        let mut end = line.end;
        while end > line.start && is_line_break(self.chars[end - 1].unicode) {
            end -= 1;
        }
        line.start..end
    }

    fn line_containing(&self, char_index: usize) -> Option<Range<usize>> {
        let index = self
            .line_ranges
            .partition_point(|line| line.end <= char_index);
        self.line_ranges
            .get(index)
            .filter(|line| line.start <= char_index)
            .cloned()
    }

    /// Groups the characters in a range into lines of text, with the bounds of each line.
    fn group_lines(&self, range: Range<usize>) -> Vec<(Range<usize>, Rect)> {
        let mut lines: Vec<(Range<usize>, Rect)> = Vec::new();
        for char_index in range {
            let Some(rect) = self.rect(char_index) else {
                if let Some((line_range, _)) = lines.last_mut() {
                    line_range.end = char_index + 1;
                }
                continue;
            };
            match lines.last_mut() {
                Some((line_range, line))
                    if continues_line(line, &rect, self.is_vertical(char_index)) =>
                {
                    *line = line.union(&rect);
                    line_range.end = char_index + 1;
                }
                _ => lines.push((char_index..char_index + 1, rect)),
            }
        }
        lines
    }

    /// Rectangles covering a range of characters: one per line of text, extended to meet
    /// the lines above and below where they are close. Consecutive rectangles never
    /// overlap, so a translucent highlight has an even color with no darker seams.
    pub fn selection_rects(&self, range: Range<usize>) -> Vec<PageFraction> {
        let rects = self
            .group_lines(range)
            .into_iter()
            .map(|(_, rect)| rect)
            .collect();
        self.highlight_rects(rects)
    }

    fn highlight_rects(&self, mut rects: Vec<Rect>) -> Vec<PageFraction> {
        for index in 1..rects.len() {
            let (before, after) = rects.split_at_mut(index);
            if let (Some(previous), Some(next)) = (before.last_mut(), after.first_mut()) {
                separate(previous, next);
            }
        }
        rects
            .into_iter()
            .filter(|rect| rect.width() > 0.0 && rect.height() > 0.0)
            .map(|rect| self.to_fraction(rect))
            .collect()
    }

    /// Appends the text of a range of characters as it would be copied. PDFium starts a new
    /// line wherever the baseline moves, as it does around a superscript, so line breaks
    /// within a line of text as laid out are copied as a space, or nothing where the text
    /// on either side touches.
    pub fn push_text(&self, range: Range<usize>, text: &mut String) {
        let range = range.start.min(self.chars.len())..range.end.min(self.chars.len());
        let mut in_line_break = false;
        let unicode = range.filter_map(|char_index| {
            let unicode = self.chars[char_index].unicode;
            let was_in_line_break = in_line_break;
            in_line_break = false;
            if !is_line_break(unicode) {
                return Some(unicode);
            }
            match self.break_within_line(char_index) {
                None => Some(unicode),
                Some(_) if was_in_line_break => {
                    in_line_break = true;
                    None
                }
                Some(separated) => {
                    in_line_break = true;
                    separated.then_some(' ' as u32)
                }
            }
        });
        push_text(unicode, text);
    }

    /// For a line break with text after it on the same line, whether the text on either
    /// side of it is far enough apart to be separate words.
    fn break_within_line(&self, char_index: usize) -> Option<bool> {
        let line = self.line_containing(char_index)?;
        let next = (char_index + 1..line.end).find(|index| self.rect(*index).is_some())?;
        let previous = (line.start..char_index)
            .rev()
            .find(|index| self.rect(*index).is_some())?;
        let (mut previous_rect, mut next_rect) = (self.rect(previous)?, self.rect(next)?);
        if self.is_vertical(next) {
            previous_rect = previous_rect.transposed();
            next_rect = next_rect.transposed();
        }
        let gap = (next_rect.left - previous_rect.right).max(previous_rect.left - next_rect.right);
        Some(gap > WORD_GAP * previous_rect.height().max(next_rect.height()))
    }
}

/// The smallest gap between characters, relative to the height of the text, that
/// separates words.
const WORD_GAP: f32 = 0.15;

fn is_line_break(unicode: u32) -> bool {
    unicode == 0x0d || unicode == 0x0a
}

/// Whether a character continues a line of text: it sits at the same height (or, in a line
/// running down the page, the same horizontal position) and follows on without a gap wide
/// enough to separate columns or table cells.
fn continues_line(line: &Rect, rect: &Rect, vertical: bool) -> bool {
    let (line, rect) = if vertical {
        (line.transposed(), rect.transposed())
    } else {
        (*line, *rect)
    };
    let thickness = line.height().min(rect.height());
    let gap = (rect.left - line.right).max(line.left - rect.right);
    line.vertical_overlap(&rect) > thickness / 2.0 && gap < 1.5 * line.height().max(rect.height())
}

/// Makes two consecutive rectangles meet instead of overlapping, and closes small gaps
/// between lines so that a paragraph is highlighted as one block.
fn separate(previous: &mut Rect, next: &mut Rect) {
    let stacked = previous.horizontal_overlap(next) > 0.0
        && next.top - previous.bottom < previous.height().min(next.height()) / 2.0
        && previous.center().1 < next.center().1;
    let side_by_side = previous.vertical_overlap(next) > 0.0
        && next.left - previous.right < previous.width().min(next.width()) / 2.0
        && previous.center().0 < next.center().0;
    if stacked
        && (!side_by_side || previous.vertical_overlap(next) < previous.horizontal_overlap(next))
    {
        let middle = (previous.bottom + next.top) / 2.0;
        previous.bottom = middle.max(previous.top);
        next.top = middle.min(next.bottom);
    } else if side_by_side {
        let middle = (previous.right + next.left) / 2.0;
        previous.right = middle.max(previous.left);
        next.left = middle.min(next.right);
    }
}

/// Appends text as PDFium reports it, with line breaks as `\n`, the hyphens PDFium marks
/// at line ends as `-`, and typographic ligatures spelled out.
fn push_text(unicode: impl IntoIterator<Item = u32>, text: &mut String) {
    let mut after_carriage_return = false;
    for value in unicode {
        let previous_was_carriage_return = after_carriage_return;
        after_carriage_return = value == 0x0d;
        match value {
            0x0d => text.push('\n'),
            0x0a if previous_was_carriage_return => {}
            0x02 => text.push('-'),
            0xfb00 => text.push_str("ff"),
            0xfb01 => text.push_str("fi"),
            0xfb02 => text.push_str("fl"),
            0xfb03 => text.push_str("ffi"),
            0xfb04 => text.push_str("ffl"),
            0xfb05 | 0xfb06 => text.push_str("st"),
            _ => match char::from_u32(value) {
                Some(character)
                    if (!character.is_control() || character == '\n' || character == '\t')
                        && character != '\u{fffe}'
                        && character != '\u{feff}' =>
                {
                    text.push(character)
                }
                _ => {}
            },
        }
    }
}

/// Appends the copied text of a page, on a new line after the text of earlier pages.
pub fn append_page_text(text: &mut String, page_text: &str) {
    if !text.is_empty() && !page_text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(page_text);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Characters laid out in lines: each line is `(text, top)`, characters are 0.01 wide
    /// and 0.02 tall, and PDFium-style generated "\r\n" separates the lines.
    fn page(lines: &[(&str, f32)]) -> PageChars {
        let mut chars = Vec::new();
        for (line_index, (text, top)) in lines.iter().enumerate() {
            if line_index > 0 {
                for unicode in [0x0d, 0x0a] {
                    chars.push(PageChar {
                        unicode,
                        bounds: None,
                    });
                }
            }
            for (column, character) in text.chars().enumerate() {
                let left = 0.1 + column as f32 * 0.01;
                chars.push(PageChar {
                    unicode: character as u32,
                    bounds: (character != ' ').then_some(PageFraction {
                        left,
                        top: *top,
                        right: left + 0.01,
                        bottom: top + 0.02,
                    }),
                });
            }
        }
        PageChars::new(
            chars,
            PageSize {
                width: 100.0,
                height: 100.0,
            },
        )
    }

    fn overlaps(a: &PageFraction, b: &PageFraction) -> bool {
        a.left.max(b.left) < a.right.min(b.right) && a.top.max(b.top) < a.bottom.min(b.bottom)
    }

    #[test]
    fn test_hit_test() {
        let page = page(&[("hello world", 0.1), ("second line", 0.13)]);
        // Inside "e": the caret goes before or after it depending on the side.
        let hit = page.hit_test(0.112, 0.11).unwrap();
        assert_eq!((hit.char_index, hit.caret), (1, 1));
        let hit = page.hit_test(0.118, 0.11).unwrap();
        assert_eq!((hit.char_index, hit.caret), (1, 2));
        // Left of the second line, in the margin: its first character.
        let hit = page.hit_test(0.02, 0.14).unwrap();
        assert_eq!((hit.char_index, hit.caret), (13, 13));
        // Far right of the first line: after its last character.
        let hit = page.hit_test(0.9, 0.105).unwrap();
        assert_eq!((hit.char_index, hit.caret), (10, 11));
        // Below all text: the nearest character of the last line.
        let hit = page.hit_test(0.135, 0.9).unwrap();
        assert_eq!(hit.char_index, 16);
        assert!(page.hit_test(0.5, 0.5).is_some());
        assert!(
            PageChars::new(
                Vec::new(),
                PageSize {
                    width: 1.0,
                    height: 1.0
                }
            )
            .hit_test(0.5, 0.5)
            .is_none()
        );
    }

    #[test]
    fn test_word_and_line_ranges() {
        let page = page(&[("hello world", 0.1), ("second line", 0.13)]);
        assert_eq!(page.word_range(1), 0..5);
        assert_eq!(page.word_range(7), 6..11);
        // A space is selected on its own.
        assert_eq!(page.word_range(5), 5..6);
        assert_eq!(page.line_range(3), 0..11);
        assert_eq!(page.line_range(15), 13..24);
        // A line break belongs to the line it ends.
        assert_eq!(page.line_range(11), 0..11);
    }

    fn page_from_boxes(boxes: &[(char, Option<(f32, f32, f32, f32)>)]) -> PageChars {
        let chars = boxes
            .iter()
            .map(|(character, bounds)| PageChar {
                unicode: *character as u32,
                bounds: bounds.map(|(left, top, right, bottom)| PageFraction {
                    left,
                    top,
                    right,
                    bottom,
                }),
            })
            .collect();
        PageChars::new(
            chars,
            PageSize {
                width: 100.0,
                height: 100.0,
            },
        )
    }

    #[test]
    fn test_line_breaks_within_a_line() {
        // "ab*, c" with a raised "*", where PDFium starts new lines after the "*" and the ","
        // as the baseline moves, then "d" on the next line.
        let page = page_from_boxes(&[
            ('a', Some((0.10, 0.10, 0.11, 0.12))),
            ('b', Some((0.11, 0.10, 0.12, 0.12))),
            ('*', Some((0.12, 0.097, 0.125, 0.107))),
            ('\r', None),
            ('\n', None),
            (',', Some((0.125, 0.10, 0.13, 0.12))),
            ('\r', None),
            ('\n', None),
            ('c', Some((0.15, 0.10, 0.16, 0.12))),
            ('\r', None),
            ('\n', None),
            ('d', Some((0.10, 0.13, 0.11, 0.15))),
        ]);
        assert_eq!(page.lines.len(), 2, "{:?}", page.lines);
        assert_eq!(page.line_range(0), 0..9);
        assert_eq!(page.line_range(5), 0..9);
        assert_eq!(page.line_range(11), 11..12);
        let mut text = String::new();
        page.push_text(0..12, &mut text);
        assert_eq!(text, "ab*, c\nd");
        let mut text = String::new();
        page.push_text(4..9, &mut text);
        assert_eq!(text, ", c");
    }

    #[test]
    fn test_vertical_lines() {
        // On a page rotated by 90 degrees, lines run down the page, the next one to the left.
        let page = page_from_boxes(&[
            ('a', Some((0.50, 0.10, 0.52, 0.11))),
            ('b', Some((0.50, 0.11, 0.52, 0.12))),
            ('c', Some((0.50, 0.12, 0.52, 0.13))),
            ('\r', None),
            ('\n', None),
            ('d', Some((0.47, 0.10, 0.49, 0.11))),
            ('e', Some((0.47, 0.11, 0.49, 0.12))),
        ]);
        assert_eq!(page.lines.len(), 2, "{:?}", page.lines);
        assert_eq!(page.line_range(1), 0..3);
        assert_eq!(page.line_range(6), 5..7);
        let mut text = String::new();
        page.push_text(0..7, &mut text);
        assert_eq!(text, "abc\nde");
    }

    #[test]
    fn test_selection_rects_cover_lines_without_overlapping() {
        let page = page(&[("hello world", 0.1), ("second line", 0.125), ("third", 0.2)]);
        // One rectangle per line; the space between words is covered.
        let rects = page.selection_rects(3..21);
        assert_eq!(rects.len(), 2, "{rects:?}");
        assert!((rects[0].left - 0.13).abs() < 1e-5 && (rects[0].right - 0.21).abs() < 1e-5);
        assert!((rects[1].left - 0.1).abs() < 1e-5 && (rects[1].right - 0.18).abs() < 1e-5);
        // The 0.005 gap between the first two lines is closed at its middle.
        assert!((rects[0].bottom - 0.1225).abs() < 1e-5, "{rects:?}");
        assert_eq!(rects[0].bottom, rects[1].top);

        // The third line is too far below the second to be joined to it.
        let rects = page.selection_rects(0..page.chars.len());
        assert_eq!(rects.len(), 3);
        assert!((rects[2].top - 0.2).abs() < 1e-5, "{rects:?}");
        for (index, a) in rects.iter().enumerate() {
            for b in &rects[index + 1..] {
                assert!(!overlaps(a, b), "{a:?} overlaps {b:?}");
            }
        }
        assert_eq!(page.lines, rects);

        // Lines set closer than their height overlap; they are split at the middle.
        let tight = page_with_overlap();
        let rects = tight.selection_rects(0..tight.chars.len());
        assert_eq!(rects.len(), 2);
        assert!(!overlaps(&rects[0], &rects[1]), "{rects:?}");
        assert_eq!(rects[0].bottom, rects[1].top);

        assert!(page.selection_rects(5..6).is_empty());
        assert!(page.selection_rects(0..0).is_empty());
    }

    fn page_with_overlap() -> PageChars {
        page(&[("ab", 0.1), ("cd", 0.115)])
    }

    #[test]
    fn test_separate_columns() {
        // Two columns on the same lines are separate rectangles.
        let page = page(&[("left                         right", 0.1)]);
        let rects = page.selection_rects(0..page.chars.len());
        assert_eq!(rects.len(), 2, "{rects:?}");
    }

    #[test]
    fn test_push_text() {
        let mut text = String::new();
        let mut unicode: Vec<u32> = "exam".chars().map(|c| c as u32).collect();
        unicode.push(0x02);
        unicode.extend([0x0d, 0x0a]);
        unicode.extend("ple of the ".chars().map(|c| c as u32));
        unicode.push(0xfb01);
        unicode.extend("rst\r\nkind\u{fffe}\u{1}".chars().map(|c| c as u32));
        push_text(unicode, &mut text);
        assert_eq!(text, "exam-\nple of the first\nkind");

        append_page_text(&mut text, "next page");
        append_page_text(&mut text, "");
        assert_eq!(text, "exam-\nple of the first\nkind\nnext page");
        let mut text = String::new();
        append_page_text(&mut text, "first\n");
        append_page_text(&mut text, "second");
        assert_eq!(text, "first\nsecond");
    }

    #[test]
    fn test_page_char_range() {
        let start = TextPosition::new(1, 5);
        let end = TextPosition::new(3, 2);
        assert_eq!(page_char_range(start, end, 0, 10), None);
        assert_eq!(page_char_range(start, end, 1, 10), Some(5..10));
        assert_eq!(page_char_range(start, end, 2, 10), Some(0..10));
        assert_eq!(page_char_range(start, end, 3, 10), Some(0..2));
        assert_eq!(page_char_range(start, end, 1, 4), None);
        let end = TextPosition::page_end(1);
        assert_eq!(page_char_range(start, end, 1, 10), Some(5..10));
        assert!(TextPosition::new(1, 9) < TextPosition::page_end(1));
        assert!(TextPosition::page_end(1) < TextPosition::new(2, 0));
    }
}
