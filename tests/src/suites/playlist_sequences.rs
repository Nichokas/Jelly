//! Long edit sequences on playlists full of duplicates, checked against a model after every step.

use std::path::Path;

use crate::harness::media::{fixture, link};
use crate::harness::*;
use crate::json;

/// The playable titles. One letter stands for each.
const TITLES: [(char, &str, &str); 5] = [
    ('F', "Movie", "A film"),
    ('T', "Audio", "Track"),
    ('B', "Movie", "Sequence Bravo"),
    ('C', "Movie", "Sequence Charlie"),
    ('D', "Audio", "Sequence Delta"),
];

#[derive(Clone, Copy, Debug)]
enum Step {
    /// Titles, and where to insert them. None appends.
    Add(&'static str, Option<usize>),
    Move(usize, usize),
    /// Positions before any of them is deleted.
    Delete(&'static [usize]),
    Restart,
}
use Step::{Add, Delete, Move, Restart};

struct Playlist<'a> {
    client: Client,
    path: String,
    ids: &'a [(char, String)],
    model: Vec<char>,
}

impl Playlist<'_> {
    fn id(&self, letter: char) -> &str {
        &self.ids.iter().find(|(known, _)| *known == letter).expect("a known title").1
    }

    fn letters(&self, rows: &Json) -> Vec<char> {
        let letter = |row: &Json| self.ids.iter().find(|(_, id)| row["Id"] == id).expect("a known item").0;
        rows.iter().map(letter).collect()
    }

    /// The entry IDs, after checking the whole playlist against the model.
    fn entries(&self, step: &str) -> Vec<String> {
        let page = self.client.get(format!("{}/Items", self.path));
        assert!(page["StartIndex"] == 0 && page["TotalRecordCount"] == self.model.len(), "{step} {page}");
        assert_eq!(self.letters(&page["Items"]), self.model, "{step}");
        let entries: Vec<String> = page.items().iter().map(|row| row["PlaylistItemId"].str().into()).collect();
        let mut distinct = entries.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), entries.len(), "{step} {entries:?}");
        entries
    }

    fn check(&self, step: &str) {
        self.entries(step);
        let expected: Vec<_> = self.model.iter().map(|letter| self.id(*letter)).collect();
        assert_eq!(self.client.get(&self.path)["ItemIds"], expected, "{step}");
        let size = self.model.len();
        let mut starts = vec![0, 1, size / 2, size.saturating_sub(2)];
        starts.sort();
        starts.dedup();
        for start in starts.into_iter().filter(|start| *start < size) {
            let page = self.client.get(format!("{}/Items?startIndex={start}&limit=2", self.path));
            assert!(page["StartIndex"] == start && page["TotalRecordCount"] == size, "{step} {page}");
            assert_eq!(self.letters(&page["Items"]), self.model[start..size.min(start + 2)], "{step} from {start}");
        }
    }

    fn apply(&mut self, step: Step, label: &str) {
        let call = |method, path: String| self.client.call(method, format!("{}/Items{path}", self.path), 204);
        match step {
            Add(letters, position) => {
                let ids: Vec<_> = letters.chars().map(|letter| self.id(letter)).collect();
                let place = position.map_or(String::new(), |position| format!("&position={position}"));
                call("POST", format!("?ids={}{place}", ids.join(",")));
                let index = position.unwrap_or(self.model.len());
                self.model.splice(index..index, letters.chars());
            }
            Move(source, destination) => {
                call("POST", format!("/{}/Move/{destination}", self.entries(label)[source]));
                let letter = self.model.remove(source);
                self.model.insert(destination, letter);
            }
            Delete(positions) => {
                let entries = self.entries(label);
                let chosen: Vec<_> = positions.iter().map(|position| entries[*position].as_str()).collect();
                call("DELETE", format!("?entryIds={}", chosen.join(",")));
                let mut index = 0..;
                self.model.retain(|_| !positions.contains(&index.next().unwrap()));
            }
            Restart => unreachable!("the scenario restarts the server"),
        }
    }
}

fn scenario(launch: &Launch, password: &str, ids: &[(char, String)], title: &str, initial: &str, steps: &[Step]) {
    let mut server = launch.start();
    let client = server.login("viewer", password);
    let mut playlist = Playlist { client, path: String::new(), ids, model: initial.chars().collect() };
    let chosen: Vec<_> = playlist.model.iter().map(|letter| playlist.id(*letter)).collect();
    let created = playlist.client.post("/Playlists", json!({"Name": title, "Ids": chosen}), 200).json();
    playlist.path = format!("/Playlists/{}", created["Id"].str());
    playlist.check(&format!("{title}: create"));
    for (number, step) in steps.iter().enumerate() {
        let label = format!("{title}: step {number} {step:?}");
        if let Restart = step {
            server.stop();
            server = launch.start();
            playlist.client = server.login("viewer", password);
        } else {
            playlist.apply(*step, &label);
        }
        playlist.check(&label);
    }
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, audio) = fixture(&media);
    link(&movie, media.join("Sequence Bravo.mp4"));
    link(&movie, media.join("Sequence Charlie.mp4"));
    link(&audio, media.join("Sequence Delta.flac"));
    let password = secret();
    let launch = Launch::new(directory, &password);
    let server = launch.start();
    let client = server.login("viewer", &password);
    let ids = TITLES.map(|(letter, kind, name)| {
        let page = client.get(format!("/Items?includeItemTypes={kind}"));
        (letter, page["Items"].sole("Name", name)["Id"].str().to_string())
    });
    server.stop();

    // Every move within five entries, with a restart in the middle.
    let mut steps = Vec::new();
    for source in 0..5 {
        for destination in 0..5 {
            steps.push(Move(source, destination));
            if (source, destination) == (2, 2) {
                steps.push(Restart);
            }
        }
    }
    steps.extend([
        Add("FF", Some(1)),
        Delete(&[0, 6]),
        Add("TFT", Some(3)),
        Delete(&[2, 5, 7]),
        Restart,
        Delete(&[0, 1, 2, 3, 4]),
        Add("DFD", Some(0)),
        Restart,
    ]);
    let play = |title, initial, steps: &[Step]| scenario(&launch, &password, &ids, title, initial, steps);
    play("Sequence move matrix", "FTFCD", &steps);
    play(
        "Sequence insert boundaries",
        "T",
        &[
            Add("FB", Some(0)),
            Add("FCF", Some(2)),
            Add("DD", None),
            Move(7, 0),
            Move(0, 7),
            Delete(&[7, 3, 0]),
            Add("B", Some(1)),
            Restart,
            Delete(&[1, 2, 3]),
            Add("FT", Some(0)),
            Move(0, 4),
            Move(4, 0),
            Move(2, 4),
            Move(4, 2),
            Restart,
            Delete(&[0, 4]),
        ],
    );
    play(
        "Sequence duplicate occurrences",
        "FTFBFC",
        &[
            Delete(&[4, 0]),
            Move(1, 3),
            Add("FF", Some(2)),
            Delete(&[2, 3]),
            Restart,
            Add("F", Some(0)),
            Delete(&[4]),
            Move(0, 3),
            Restart,
        ],
    );
}
