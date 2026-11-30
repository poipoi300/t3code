//! What keeps the composer's parsers linear: text arrives from the clipboard and from restored
//! drafts, so a search repeated for every opener must not rescan what an earlier one covered.
use super::document::{utf16_byte_offset, utf16_len};

/// The next position at or after a point where something is. A caller whose points move forward
/// reads the text once.
#[derive(Default)]
pub(crate) struct Next {
    from: usize,
    found: Option<Option<usize>>,
}
impl Next {
    /// `find` answers for `from` alone; its answer also holds for every point up to it.
    pub(crate) fn at(
        &mut self,
        from: usize,
        find: impl FnOnce() -> Option<usize>,
    ) -> Option<usize> {
        if let Some(found) = self.found
            && self.from <= from
            && found.is_none_or(|found| from <= found)
        {
            return found;
        }
        let found = find();
        self.from = from;
        self.found = Some(found);
        found
    }

    /// The next byte position of a character that `is` accepts.
    pub(crate) fn char(
        &mut self,
        text: &str,
        from: usize,
        is: impl FnMut(char) -> bool,
    ) -> Option<usize> {
        self.at(from, || text[from..].find(is).map(|at| from + at))
    }
}

/// Runs of one character (or lines of one kind), to find the next one at least so long.
pub(crate) struct Runs {
    starts: Vec<usize>,
    /// A max segment tree over the lengths: the root at 1, the leaves from `leaves`.
    tree: Vec<usize>,
    leaves: usize,
}
impl Runs {
    /// `runs` are `(start, length)` with starts ascending.
    pub(crate) fn new(runs: impl IntoIterator<Item = (usize, usize)>) -> Self {
        let (starts, lengths): (Vec<_>, Vec<_>) = runs.into_iter().unzip();
        let leaves = starts.len().next_power_of_two();
        let mut tree = vec![0; 2 * leaves];
        tree[leaves..leaves + lengths.len()].copy_from_slice(&lengths);
        for node in (1..leaves).rev() {
            tree[node] = tree[2 * node].max(tree[2 * node + 1]);
        }
        Self {
            starts,
            tree,
            leaves,
        }
    }

    /// Every maximal run of `byte` in `text`.
    pub(crate) fn of(text: &str, byte: u8) -> Self {
        let bytes = text.as_bytes();
        let mut at = 0;
        Self::new(std::iter::from_fn(move || {
            at += bytes[at..].iter().position(|found| *found == byte)?;
            let start = at;
            at += bytes[at..]
                .iter()
                .take_while(|found| **found == byte)
                .count();
            Some((start, at - start))
        }))
    }

    /// The first run starting at or after `from` that is `length` long or longer.
    pub(crate) fn first_at_least(&self, from: usize, length: usize) -> Option<(usize, usize)> {
        let first = self.starts.partition_point(|start| *start < from);
        if first == self.starts.len() {
            return None;
        }
        let mut node = self.leaves + first;
        while self.tree[node] < length {
            // Up while this is a right child, then across to the subtree that follows.
            while node & 1 == 1 {
                node >>= 1;
                if node == 0 {
                    return None;
                }
            }
            node += 1;
        }
        while node < self.leaves {
            node *= 2;
            if self.tree[node] < length {
                node += 1;
            }
        }
        let index = node - self.leaves;
        self.starts
            .get(index)
            .map(|start| (*start, self.tree[node]))
    }

    /// The longest run starting at or after `from`, no more than `cap` of it counted.
    pub(crate) fn longest_from(&self, from: usize, cap: usize) -> usize {
        let (mut low, mut high) = (0, cap);
        while low < high {
            let middle = high - (high - low) / 2;
            if self.first_at_least(from, middle).is_some() {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        low
    }
}

const STRIDE: usize = 64;

/// Many UTF-16 offset conversions over one string, each without rescanning it.
pub(crate) struct Utf16Offsets<'a> {
    text: &'a str,
    /// `(units, byte)` of every [`STRIDE`]th character.
    marks: Vec<(usize, usize)>,
}
impl<'a> Utf16Offsets<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        let mut marks = Vec::with_capacity(text.len() / STRIDE + 1);
        let mut units = 0;
        for (count, (byte, ch)) in text.char_indices().enumerate() {
            if count % STRIDE == 0 {
                marks.push((units, byte));
            }
            units += ch.len_utf16();
        }
        Self { text, marks }
    }

    /// [`utf16_byte_offset`].
    pub(crate) fn byte(&self, units: usize) -> Option<usize> {
        let index = self.marks.partition_point(|mark| mark.0 <= units);
        let (mark, byte) = index.checked_sub(1).map_or((0, 0), |i| self.marks[i]);
        utf16_byte_offset(&self.text[byte..], units - mark).map(|offset| byte + offset)
    }

    /// The length in UTF-16 units of the text before `byte`, a character boundary.
    pub(crate) fn units(&self, byte: usize) -> usize {
        let index = self.marks.partition_point(|mark| mark.1 <= byte);
        let (units, mark) = index.checked_sub(1).map_or((0, 0), |i| self.marks[i]);
        units + utf16_len(&self.text[mark..byte])
    }

    /// The text between two UTF-16 offsets.
    pub(crate) fn slice(&self, from: usize, to: usize) -> Option<&'a str> {
        self.text.get(self.byte(from)?..self.byte(to)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_find_the_first_long_enough_run_like_a_scan() {
        let text = "`a```b``c`````d`e``";
        let runs = Runs::of(text, b'`');
        for from in 0..=text.len() {
            for length in 1..7 {
                let scan = (from..text.len()).find(|&at| {
                    (at == 0 || text.as_bytes()[at - 1] != b'`')
                        && text[at..].starts_with(&"`".repeat(length))
                });
                assert_eq!(
                    runs.first_at_least(from, length).map(|run| run.0),
                    scan,
                    "from {from}, {length}"
                );
            }
        }
        assert_eq!(runs.longest_from(0, 9), 5);
        assert_eq!(runs.longest_from(0, 2), 2);
        assert_eq!(runs.longest_from(text.len(), 4), 0);
        assert_eq!(Runs::of("", b'`').first_at_least(0, 1), None);
    }

    #[test]
    fn offsets_match_a_scan_from_the_start() {
        let text = "a😀é\n".repeat(100);
        let offsets = Utf16Offsets::new(&text);
        for units in 0..=utf16_len(&text) + 1 {
            assert_eq!(offsets.byte(units), utf16_byte_offset(&text, units));
        }
        for (byte, _) in text.char_indices() {
            assert_eq!(offsets.units(byte), utf16_len(&text[..byte]));
        }
        assert_eq!(offsets.units(text.len()), utf16_len(&text));
        assert_eq!(Utf16Offsets::new("").byte(0), Some(0));
    }
}
