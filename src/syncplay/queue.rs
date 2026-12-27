//! A SyncPlay group's play queue. The playing entry is tracked by its playlist item id,
//! so moves, removals and shuffles never need index fix-ups.

use rand::seq::SliceRandom;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Repeat {
    One,
    All,
    #[default]
    None,
}

impl Repeat {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value.to_ascii_lowercase().as_str() {
            "repeatone" => Self::One,
            "repeatall" => Self::All,
            "repeatnone" => Self::None,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::One => "RepeatOne",
            Self::All => "RepeatAll",
            Self::None => "RepeatNone",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub item: String,
    pub id: String,
}

#[derive(Default)]
pub struct Queue {
    sorted: Vec<Entry>,
    /// Present while shuffle mode is on. Holds the same entries as `sorted`.
    shuffled: Option<Vec<Entry>>,
    playing: Option<String>,
    repeat: Repeat,
}

fn entries(items: Vec<String>) -> Vec<Entry> {
    items
        .into_iter()
        .map(|item| Entry {
            item,
            id: Uuid::new_v4().simple().to_string(),
        })
        .collect()
}

impl Queue {
    pub fn len(&self) -> usize {
        self.sorted.len()
    }

    pub(super) fn active(&self) -> &[Entry] {
        self.shuffled.as_deref().unwrap_or(&self.sorted)
    }

    fn index_of(&self, id: &str) -> Option<usize> {
        self.active().iter().position(|entry| entry.id == id)
    }

    pub fn playing(&self) -> Option<&str> {
        self.playing.as_deref()
    }

    pub fn playing_index(&self) -> Option<usize> {
        self.playing.as_deref().and_then(|id| self.index_of(id))
    }

    /// Replaces the queue and plays the entry at `index`, which the caller has bounds-checked.
    pub fn set(&mut self, items: Vec<String>, index: usize) {
        self.sorted = entries(items);
        self.playing = Some(self.sorted[index].id.clone());
        if self.shuffled.is_some() {
            self.shuffle();
        }
    }

    pub fn add(&mut self, items: Vec<String>, next: bool) {
        let mut added = entries(items);
        let after = |list: &[Entry], playing: Option<&str>| {
            playing
                .and_then(|id| list.iter().position(|entry| entry.id == id))
                .map_or(list.len(), |index| index + 1)
        };
        if let Some(shuffled) = &mut self.shuffled {
            let mut copy = added.clone();
            if next {
                let at = after(shuffled, self.playing.as_deref());
                shuffled.splice(at..at, copy);
            } else {
                copy.shuffle(&mut rand::thread_rng());
                shuffled.extend(copy);
            }
        }
        if next {
            let at = after(&self.sorted, self.playing.as_deref());
            self.sorted.splice(at..at, added);
        } else {
            self.sorted.append(&mut added);
        }
    }

    /// Plays the entry now at the removed playing entry's index, if any is left. Returns whether
    /// the playing entry was removed.
    fn retain(&mut self, keep: impl Fn(&Entry) -> bool) -> bool {
        let index = self.playing_index();
        self.sorted.retain(&keep);
        if let Some(shuffled) = &mut self.shuffled {
            shuffled.retain(&keep);
        }
        if self.playing_index().is_some() {
            return false;
        }
        let active = self.active();
        self.playing = index
            .and_then(|index| active.get(index).or(active.last()))
            .map(|entry| entry.id.clone());
        index.is_some()
    }

    pub fn remove(&mut self, ids: &[String]) -> bool {
        self.retain(|entry| !ids.contains(&entry.id))
    }

    pub fn clear(&mut self, clear_playing: bool) -> bool {
        let playing = self.playing.clone().filter(|_| !clear_playing);
        let removed = self.retain(|entry| Some(&entry.id) == playing.as_ref());
        if clear_playing {
            self.playing = None;
        }
        removed
    }

    pub fn move_to(&mut self, id: &str, index: usize) -> bool {
        let list = self.shuffled.as_mut().unwrap_or(&mut self.sorted);
        let Some(from) = list.iter().position(|entry| entry.id == id) else {
            return false;
        };
        let entry = list.remove(from);
        list.insert(index.min(list.len()), entry);
        true
    }

    pub fn set_playing(&mut self, id: &str) -> bool {
        let found = self.index_of(id).is_some();
        if found {
            self.playing = Some(id.to_owned());
        }
        found
    }

    /// Steps by `step` (±1), honoring repeat mode. Returns whether an entry is now playing.
    pub fn step(&mut self, step: isize) -> bool {
        let Some(index) = self.playing_index() else {
            return false;
        };
        if self.repeat() == Repeat::One {
            return true;
        }
        let len = self.active().len() as isize;
        let target = index as isize + step;
        let target = match (0..len).contains(&target) {
            true => target,
            false if self.repeat() == Repeat::All => target.rem_euclid(len),
            false => return false,
        };
        self.playing = Some(self.active()[target as usize].id.clone());
        true
    }

    pub fn repeat(&self) -> Repeat {
        self.repeat
    }

    pub fn set_repeat(&mut self, repeat: Repeat) {
        self.repeat = repeat;
    }

    /// Shuffles with the playing entry first, as Jellyfin does.
    fn shuffle(&mut self) {
        let mut list = self.sorted.clone();
        list.shuffle(&mut rand::thread_rng());
        if let Some(index) = self
            .playing
            .as_deref()
            .and_then(|id| list.iter().position(|entry| entry.id == id))
        {
            list.swap(0, index);
        }
        self.shuffled = Some(list);
    }

    pub fn set_shuffle(&mut self, on: bool) {
        if on {
            self.shuffle();
        } else {
            self.shuffled = None;
        }
    }

    pub fn is_shuffled(&self) -> bool {
        self.shuffled.is_some()
    }

    pub fn playlist(&self) -> Value {
        self.active()
            .iter()
            .map(|entry| json!({"ItemId": entry.item, "PlaylistItemId": entry.id}))
            .collect()
    }

    pub fn modes(&self) -> (&'static str, &'static str) {
        let shuffle = if self.is_shuffled() {
            "Shuffle"
        } else {
            "Sorted"
        };
        (shuffle, self.repeat().name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(items: &[&str], index: usize) -> Queue {
        let mut queue = Queue::default();
        queue.set(items.iter().map(|item| item.to_string()).collect(), index);
        queue
    }

    fn items(queue: &Queue) -> Vec<&str> {
        queue
            .active()
            .iter()
            .map(|entry| entry.item.as_str())
            .collect()
    }

    fn playing_item(queue: &Queue) -> Option<&str> {
        queue
            .playing_index()
            .map(|index| queue.active()[index].item.as_str())
    }

    #[test]
    fn next_and_previous_follow_repeat_mode() {
        let mut queue = queue(&["a", "b", "c"], 2);
        assert!(!queue.step(1));
        assert_eq!(playing_item(&queue), Some("c"));
        queue.set_repeat(Repeat::All);
        assert!(queue.step(1));
        assert_eq!(playing_item(&queue), Some("a"));
        assert!(queue.step(-1));
        assert_eq!(playing_item(&queue), Some("c"));
        queue.set_repeat(Repeat::One);
        assert!(queue.step(1));
        assert_eq!(playing_item(&queue), Some("c"));
        queue.set_repeat(Repeat::None);
        assert!(queue.step(-1) && queue.step(-1));
        assert!(!queue.step(-1));
        assert_eq!(playing_item(&queue), Some("a"));
    }

    #[test]
    fn removing_the_playing_entry_plays_its_successor_or_the_last() {
        let mut queue = queue(&["a", "b", "c"], 1);
        let b = queue.playing().unwrap().to_owned();
        assert!(queue.remove(&[b]));
        assert_eq!(playing_item(&queue), Some("c"));
        let first = queue.active()[0].id.clone();
        assert!(!queue.remove(&[first]));
        assert_eq!(items(&queue), ["c"]);
        let c = queue.playing().unwrap().to_owned();
        assert!(queue.remove(&[c]));
        assert_eq!(queue.playing(), None);
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn clear_keeps_only_the_playing_entry_unless_asked() {
        let mut queue = queue(&["a", "b", "c"], 1);
        assert!(!queue.clear(false));
        assert_eq!(items(&queue), ["b"]);
        assert!(queue.clear(true));
        assert_eq!((queue.len(), queue.playing()), (0, None));
    }

    #[test]
    fn queue_next_inserts_after_the_playing_entry_in_both_orders() {
        let mut queue = queue(&["a", "b", "c"], 0);
        queue.add(vec!["x".into()], true);
        queue.add(vec!["z".into()], false);
        assert_eq!(items(&queue), ["a", "x", "b", "c", "z"]);
        queue.set_shuffle(true);
        queue.add(vec!["n".into()], true);
        assert_eq!(items(&queue)[..2], ["a", "n"]);
        queue.set_shuffle(false);
        assert_eq!(items(&queue), ["a", "n", "x", "b", "c", "z"]);
    }

    #[test]
    fn shuffle_keeps_entries_and_plays_the_current_one_first() {
        let names: Vec<String> = (0..50).map(|n| n.to_string()).collect();
        let mut queue = Queue::default();
        queue.set(names.clone(), 17);
        queue.set_shuffle(true);
        assert_eq!(queue.playing_index(), Some(0));
        assert_eq!(playing_item(&queue), Some("17"));
        let mut shuffled: Vec<String> = items(&queue).iter().map(|item| item.to_string()).collect();
        assert_ne!(shuffled, names);
        shuffled.sort_by_key(|name| name.parse::<u32>().unwrap());
        assert_eq!(shuffled, names);
        queue.set_shuffle(false);
        assert_eq!(queue.playing_index(), Some(17));
    }

    #[test]
    fn move_clamps_the_target_index() {
        let mut queue = queue(&["a", "b", "c"], 0);
        let a = queue.active()[0].id.clone();
        assert!(queue.move_to(&a, 99));
        assert_eq!(items(&queue), ["b", "c", "a"]);
        assert_eq!(queue.playing_index(), Some(2));
        assert!(!queue.move_to("missing", 0));
    }
}
