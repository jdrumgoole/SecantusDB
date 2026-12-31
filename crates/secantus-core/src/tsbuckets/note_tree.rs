//! The memory of the sorted tree that the notes of one part stand in. It has the shape that the notes
//! give it by the order in which they come and go.

/// The most notes in a node.
const ROOM: usize = 5;
/// A node with fewer is joined with one beside it, or takes notes from it.
const FEW: usize = ROOM / 2;
/// The most notes that move from one node to another when one goes.
const MOVED: usize = ROOM / 2 + 1;
const HEAD: usize = 16;
const NOTE: usize = 48;
const CHILDREN: usize = 8 * (ROOM + 1);

/// The number of a group of series, and the lowest time turned round.
pub type Place = (u64, i64);

/// The place of a note: later ones come first.
pub fn place_of(group: u64, lowest: i64) -> Place {
    (group, !lowest)
}

#[derive(Debug, Default)]
struct Node {
    notes: Vec<Place>,
    /// One more than notes, or none in a leaf.
    children: Vec<Node>,
}

#[derive(Debug, Default)]
pub struct NoteTree {
    root: Node,
    /// The room of a root that is a leaf; it grows up to [`ROOM`].
    root_room: usize,
    nodes: usize,
    inner: usize,
}

impl NoteTree {
    pub fn bytes(&self) -> i64 {
        let bytes = match self.nodes {
            0 => 0,
            1 => HEAD + self.root_room * NOTE,
            nodes => nodes * (HEAD + ROOM * NOTE) + self.inner * CHILDREN,
        };
        bytes as i64
    }

    pub fn insert(&mut self, place: Place) {
        if self.nodes == 0 {
            self.nodes = 1;
            self.root_room = 1;
        } else if self.nodes == 1 && self.root.notes.len() == self.root_room {
            self.root_room = (2 * self.root_room).min(ROOM);
        }
        if let Some(entry) = self.root.insert(place, &mut self.nodes, &mut self.inner) {
            let split = self.root.split(entry, &mut self.nodes, &mut self.inner);
            let left = std::mem::take(&mut self.root);
            self.root = Node {
                notes: vec![split.note],
                children: vec![left],
            };
            self.root.children.extend(split.after);
            self.nodes += 1;
            self.inner += 1;
        }
    }

    pub fn remove(&mut self, place: Place) {
        let _ = self.root.remove(place, &mut self.nodes, &mut self.inner);
        if self.root.notes.is_empty() {
            self.nodes = self.nodes.saturating_sub(1);
            if let Some(only) = self.root.children.pop() {
                self.root = only;
                self.inner -= 1;
                self.root_room = ROOM;
            }
        }
    }
}

/// A note that goes to place `at` of a node, with the child after it when the node is not a leaf.
struct Entry {
    at: usize,
    note: Place,
    after: Option<Node>,
}

impl Node {
    fn is_leaf(&self) -> bool {
        self.children.is_empty()
    }

    fn position(&self, place: Place) -> usize {
        self.notes.partition_point(|&note| note < place)
    }

    /// Adds a note. Gives what does not fit into this node any more.
    fn insert(&mut self, place: Place, nodes: &mut usize, inner: &mut usize) -> Option<Entry> {
        let at = self.position(place);
        let entry = if self.is_leaf() {
            let (note, after) = (place, None);
            Entry { at, note, after }
        } else {
            let entry = self.children[at].insert(place, nodes, inner)?;
            let entry = self.make_way(at, entry)?;
            let after = self.children[at].split(entry, nodes, inner);
            Entry { at, ..after }
        };
        if self.notes.len() == ROOM {
            return Some(entry);
        }
        self.put(entry);
        None
    }

    fn put(&mut self, entry: Entry) {
        self.notes.insert(entry.at, entry.note);
        if let Some(after) = entry.after {
            self.children.insert(entry.at + 1, after);
        }
    }

    /// Moves notes of the full child `at` to the one before or after it when there is room, and puts the entry
    /// where it then belongs. Gives the entry back when both are full, too.
    fn make_way(&mut self, at: usize, mut entry: Entry) -> Option<Entry> {
        let inside = entry.at;
        if at > 0 {
            let room = ROOM - self.children[at - 1].notes.len();
            let moved = (room / (1 + usize::from(inside < ROOM))).max(1);
            if room > 0 && (inside >= moved || moved < room) {
                self.move_left(at - 1, moved);
                if inside >= moved {
                    entry.at = inside - moved;
                    self.children[at].put(entry);
                } else {
                    let left = &mut self.children[at - 1];
                    entry.at = left.notes.len() + 1 + inside - moved;
                    left.put(entry);
                }
                return None;
            }
        }
        if at + 1 < self.children.len() {
            let room = ROOM - self.children[at + 1].notes.len();
            let moved = (room / (1 + usize::from(inside > 0))).max(1);
            if room > 0 && (inside <= ROOM - moved || moved < room) {
                self.move_right(at, moved);
                let count = self.children[at].notes.len();
                if inside <= count {
                    self.children[at].put(entry);
                } else {
                    entry.at = inside - count - 1;
                    self.children[at + 1].put(entry);
                }
                return None;
            }
        }
        Some(entry)
    }

    /// From child `at + 1` to child `at`.
    fn move_left(&mut self, at: usize, count: usize) {
        for _ in 0..count {
            let note = self.children[at + 1].notes.remove(0);
            let note = std::mem::replace(&mut self.notes[at], note);
            self.children[at].notes.push(note);
            if !self.children[at + 1].is_leaf() {
                let child = self.children[at + 1].children.remove(0);
                self.children[at].children.push(child);
            }
        }
    }

    /// From child `at` to child `at + 1`.
    fn move_right(&mut self, at: usize, count: usize) {
        for _ in 0..count {
            let Some(note) = self.children[at].notes.pop() else {
                return;
            };
            let note = std::mem::replace(&mut self.notes[at], note);
            self.children[at + 1].notes.insert(0, note);
            if let Some(child) = self.children[at].children.pop() {
                self.children[at + 1].children.insert(0, child);
            }
        }
    }

    /// Splits this full node to take the entry in. A node that grows at one end gives nearly all to the other
    /// side. Gives the note between, and the node after it.
    fn split(&mut self, mut entry: Entry, nodes: &mut usize, inner: &mut usize) -> Entry {
        let right_count = match entry.at {
            0 => ROOM - 1,
            ROOM => 0,
            _ => ROOM / 2,
        };
        let left_count = ROOM - right_count - 1;
        let mut right = Node {
            notes: self.notes.split_off(left_count + 1),
            children: Vec::new(),
        };
        let note = self.notes[left_count];
        self.notes.truncate(left_count);
        if !self.is_leaf() {
            right.children = self.children.split_off(left_count + 1);
            *inner += 1;
        }
        *nodes += 1;
        if entry.at <= left_count {
            self.put(entry);
        } else {
            entry.at -= left_count + 1;
            right.put(entry);
        }
        Entry {
            at: 0,
            note,
            after: Some(right),
        }
    }

    /// Gives the place inside this node where something went, if so.
    fn remove(&mut self, place: Place, nodes: &mut usize, inner: &mut usize) -> Option<usize> {
        let at = self.position(place);
        let is_here = self.notes.get(at) == Some(&place);
        if self.is_leaf() {
            if is_here {
                self.notes.remove(at);
            }
            return is_here.then_some(at);
        }
        let inside = if is_here {
            // The one before it takes its place.
            let last = self.children[at].last();
            let inside = self.children[at].remove(last, nodes, inner);
            self.notes[at] = last;
            inside
        } else {
            self.children[at].remove(place, nodes, inner)
        };
        self.join(at, inside?, nodes, inner)
    }

    fn last(&self) -> Place {
        match self.children.last() {
            Some(child) => child.last(),
            None => self.notes.last().copied().unwrap_or_default(),
        }
    }

    /// Joins child `at` with one beside it when both fit into one, or takes notes over, when it has few. It
    /// takes none over from the side it lost one on: there more will go. Gives the place of the joined child.
    fn join(
        &mut self,
        at: usize,
        inside: usize,
        nodes: &mut usize,
        inner: &mut usize,
    ) -> Option<usize> {
        let count = |node: &Node, at: usize| node.children[at].notes.len();
        let own = count(self, at);
        if own >= FEW {
            return None;
        }
        let first = if at > 0 && 1 + own + count(self, at - 1) <= ROOM {
            Some(at - 1)
        } else if at + 1 < self.children.len() && 1 + own + count(self, at + 1) <= ROOM {
            Some(at)
        } else {
            None
        };
        if let Some(first) = first {
            let gone = self.children.remove(first + 1);
            let note = self.notes.remove(first);
            *nodes -= 1;
            *inner -= usize::from(!gone.is_leaf());
            let kept = &mut self.children[first];
            kept.notes.push(note);
            kept.notes.extend(gone.notes);
            kept.children.extend(gone.children);
            return Some(first);
        }
        if at + 1 < self.children.len() && count(self, at + 1) > FEW && (own == 0 || inside > 0) {
            let moved = ((count(self, at + 1) - own) / 2).min(MOVED);
            self.move_left(at, moved);
        } else if at > 0 && count(self, at - 1) > FEW && (own == 0 || inside < own) {
            let moved = ((count(self, at - 1) - own) / 2).min(MOVED);
            self.move_right(at - 1, moved);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_come_and_go() {
        let mut tree = NoteTree::default();
        let mut sizes = Vec::new();
        for i in 0..19 {
            tree.insert((0, -i));
            sizes.push(tree.bytes());
        }
        assert_eq!(sizes[..7], [64, 112, 208, 208, 256, 816, 816]);
        assert_eq!((sizes[10], sizes[11], sizes[17]), (816, 1072, 1328));
        let mut x = 1u64;
        let mut all: Vec<i64> = (0..19).map(|i| -i).collect();
        for _ in 0..3000 {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let place = (x >> 40) as i64 % 90;
            match all.iter().position(|&p| p == place) {
                Some(at) => {
                    all.remove(at);
                    tree.remove((0, place));
                }
                None => {
                    all.push(place);
                    tree.insert((0, place));
                }
            }
            let (mut nodes, mut inner, mut notes) = (0, 0, Vec::new());
            tree.root.check(&mut nodes, &mut inner, &mut notes);
            all.sort_unstable();
            assert_eq!(notes, all);
            assert_eq!((nodes, inner), (tree.nodes, tree.inner));
        }
        all.iter().for_each(|&place| tree.remove((0, place)));
        assert_eq!(tree.bytes(), 0);
    }

    impl Node {
        fn check(&self, nodes: &mut usize, inner: &mut usize, notes: &mut Vec<i64>) {
            *nodes += 1;
            *inner += usize::from(!self.is_leaf());
            assert!(self.notes.len() <= ROOM);
            assert!(self.is_leaf() || self.children.len() == self.notes.len() + 1);
            for (at, note) in self.notes.iter().enumerate() {
                if let Some(child) = self.children.get(at) {
                    child.check(nodes, inner, notes);
                }
                notes.push(note.1);
            }
            if let Some(child) = self.children.last() {
                child.check(nodes, inner, notes);
            }
        }
    }
}
