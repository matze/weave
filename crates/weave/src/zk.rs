//! Interface with the zk notebook via zk-rs.

use std::path::{Path, PathBuf};

use pulldown_cmark::{Event, Parser, TagEnd};
pub use zk_rs::Note;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to convert env var: {0}")]
    Var(#[from] std::env::VarError),
    #[error("attachment path is not a subdirectory of the notebook")]
    InvalidAttachmentPath,
    #[error("zk error: {0}")]
    Zk(#[from] zk_rs::Error),
}

pub struct Notebook {
    /// Path to the notebook.
    pub path: PathBuf,
    inner: zk_rs::Notebook,
}

impl Notebook {
    pub fn load() -> Result<Self, Error> {
        Self::open(PathBuf::from(std::env::var("ZK_NOTEBOOK_DIR")?))
    }

    /// Load the notebook at `path`.
    pub(crate) fn open(path: PathBuf) -> Result<Self, Error> {
        let inner = zk_rs::Notebook::load(&path)?;
        Ok(Self { path, inner })
    }

    /// Get the path to the attachments based on the `ZK_NOTEBOOK_DIR` and the given `subdir`.
    /// Returns an error if subdir is not actually a subdir (i.e. ../../../foo).
    pub fn attachments(&self, subdir: &Path) -> Result<PathBuf, Error> {
        let path = self.path.join(subdir);

        if !path.starts_with(&self.path) {
            return Err(Error::InvalidAttachmentPath);
        }

        Ok(path)
    }

    /// Reload the note with the given stem.
    pub fn reload(&mut self, stem: &str) -> Result<(), Error> {
        self.inner.reload(stem)?;
        Ok(())
    }

    /// Remove the note with the given stem from the in-memory notebook.
    pub fn remove(&mut self, stem: &str) {
        self.inner.remove(stem);
    }

    /// Return note with the given filename stem or `None`.
    pub fn note(&self, stem: &str) -> Option<Note> {
        self.inner.note(stem).cloned()
    }

    /// Return all notes, optionally filtered by a required tag, sorted by last modified (most recent first).
    pub fn all_notes(&self, with_tag: Option<&str>) -> Vec<&Note> {
        let mut notes: Vec<&Note> = self.inner.all_notes(with_tag).collect();
        notes.sort_by_key(|note| std::cmp::Reverse(note.modified()));
        notes
    }

    /// Return notes for given tag, optionally also requiring `with_tag`,
    /// sorted by last modified (most recent first).
    pub fn search_tag(&self, tag: &str, with_tag: Option<&str>) -> Vec<&Note> {
        let mut notes: Vec<&Note> = self
            .inner
            .all_notes(Some(tag))
            .filter(|n| with_tag.is_none_or(|t| n.has(t)))
            .collect();
        notes.sort_by_key(|note| std::cmp::Reverse(note.modified()));
        notes
    }

    /// Search notes by title, tag, and body, ranked by priority (title > tag > body).
    pub fn search(&self, query: &str, with_tag: Option<&str>) -> Vec<&Note> {
        self.inner.search(query, with_tag).collect()
    }

    /// Return all unique tags, sorted alphabetically.
    pub fn all_tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = self.inner.all_tags().map(str::to_owned).collect();
        tags.sort();
        tags
    }

    /// Return notes that wiki-link to `stem`.
    /// If `authenticated` is false, only public-tagged notes are returned.
    pub fn backlinks(&self, stem: &str, authenticated: bool) -> Vec<Note> {
        self.inner
            .backlinks(stem)
            .into_iter()
            .filter(|n| authenticated || n.has("public"))
            .cloned()
            .collect()
    }

    /// Resolve outgoing wiki-link stems to notes.
    /// If `authenticated` is false, only public-tagged notes are returned.
    pub fn outgoing_links(&self, stems: &[String], authenticated: bool) -> Vec<Note> {
        stems
            .iter()
            .filter_map(|stem| self.inner.note(stem))
            .filter(|n| authenticated || n.has("public"))
            .cloned()
            .collect()
    }

    /// Create a new note with a random 4-character zk-style ID and write it to disk.
    /// Returns the generated filename stem.
    pub fn create_note(&self, content: &str) -> std::io::Result<String> {
        use rand::RngExt;

        const CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
        let mut rng = rand::rng();

        let stem = loop {
            let id: String = (0..4)
                .map(|_| CHARS[rng.random_range(0..CHARS.len())] as char)
                .collect();
            let path = self.path.join(format!("{id}.md"));
            if !path.exists() {
                break id;
            }
        };

        std::fs::write(self.path.join(format!("{stem}.md")), content)?;
        Ok(stem)
    }
}

/// Extension trait for weave-specific [`Note`] methods.
pub trait NoteExt {
    /// Return a truncated snippet version of the note with ellipsis at the end.
    fn snippet(&self) -> String;
}

impl NoteExt for Note {
    fn snippet(&self) -> String {
        Parser::new(self.body())
            .scan(0, |len, event| {
                if *len >= 40 {
                    return None;
                }
                match event {
                    Event::Text(t) | Event::Code(t) => {
                        *len += t.len();
                        Some(Some(t))
                    }
                    Event::SoftBreak | Event::HardBreak => {
                        *len += 1;
                        Some(Some(" ".into()))
                    }
                    Event::End(
                        TagEnd::Paragraph
                        | TagEnd::Heading(_)
                        | TagEnd::Item
                        | TagEnd::CodeBlock
                        | TagEnd::BlockQuote(_),
                    ) => {
                        *len += 1;
                        Some(Some(" ".into()))
                    }
                    _ => Some(None),
                }
            })
            .flatten()
            .map(|t| t.into_string())
            .collect()
    }
}
