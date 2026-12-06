// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-s6-supervision: s6 supervision component model.
//!
//! Real implementation: supervisions, events, validation, deterministic storage.
//! Replaces the placeholder stub.

use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Supervision {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub id: String,
    pub subject: String,
    pub detail: String,
    pub timestamp: u64,
}

#[derive(Debug)]
pub enum S6SupervisionError {
    EmptySupervisionName,
    DuplicateSupervision(String),
    EmptyEventSubject,
    Io(std::io::Error),
    CorruptLine(usize),
}

impl fmt::Display for S6SupervisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySupervisionName => write!(f, "supervision name must not be empty"),
            Self::DuplicateSupervision(id) => write!(f, "duplicate supervision {:?}", id),
            Self::EmptyEventSubject => write!(f, "event subject must not be empty"),
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::CorruptLine(n) => write!(f, "corrupt store line {n}"),
        }
    }
}

impl std::error::Error for S6SupervisionError {}

pub struct S6Supervision {
    pub name: String,
    supervisions: BTreeMap<String, Supervision>,
    events: BTreeMap<String, Event>,
}

impl S6Supervision {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            supervisions: BTreeMap::new(),
            events: BTreeMap::new(),
        }
    }

    pub fn add_supervision(&mut self, item: Supervision) -> Result<(), S6SupervisionError> {
        if item.name.trim().is_empty() {
            return Err(S6SupervisionError::EmptySupervisionName);
        }
        let id = item.id.clone();
        if self.supervisions.contains_key(&id) {
            return Err(S6SupervisionError::DuplicateSupervision(id.clone()));
        }
        self.supervisions.insert(id, item);
        Ok(())
    }

    pub fn supervision_count(&self) -> usize {
        self.supervisions.len()
    }

    pub fn get_supervision(&self, id: &str) -> Option<&Supervision> {
        self.supervisions.get(id)
    }

    pub fn add_event(&mut self, event: Event) -> Result<(), S6SupervisionError> {
        if event.subject.trim().is_empty() {
            return Err(S6SupervisionError::EmptyEventSubject);
        }
        self.events.insert(event.id.clone(), event);
        Ok(())
    }

    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    pub fn get_event(&self, id: &str) -> Option<&Event> {
        self.events.get(id)
    }
    /// Iterate all items in deterministic (id-sorted) order.
    pub fn supervisions(&self) -> impl Iterator<Item = &Supervision> {
        self.supervisions.values()
    }

    /// Iterate all events in deterministic (id-sorted) order.
    pub fn events(&self) -> impl Iterator<Item = &Event> {
        self.events.values()
    }

    /// Persist items and events to `path` in a tab-separated text format.
    /// Field tabs/newlines are flattened to spaces on write.
    pub fn save_to(&self, path: &std::path::Path) -> std::io::Result<()> {
        let flat = |s: &str| s.replace(['\t', '\n', '\r'], " ");
        let mut out = String::new();
        for it in self.supervisions.values() {
            out.push_str(&format!(
                "M\t{}\t{}\t{}\t{}\n",
                flat(&it.id),
                flat(&it.name),
                flat(&it.kind),
                flat(&it.detail)
            ));
        }
        for e in self.events.values() {
            out.push_str(&format!(
                "E\t{}\t{}\t{}\t{}\n",
                flat(&e.id),
                flat(&e.subject),
                flat(&e.detail),
                e.timestamp
            ));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, out)
    }

    /// Load items and events previously written by `save_to`.
    /// Missing files yield an empty store; malformed lines are rejected.
    pub fn load_from(path: &std::path::Path) -> Result<Self, S6SupervisionError> {
        let mut store = Self::new("default");
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(store),
            Err(e) => return Err(S6SupervisionError::Io(e)),
        };
        for (lineno, line) in text.lines().enumerate() {
            let bad = || S6SupervisionError::CorruptLine(lineno + 1);
            let fields: Vec<&str> = line.split('\t').collect();
            match fields.as_slice() {
                ["M", id, name, kind, detail] => {
                    store
                        .add_supervision(Supervision {
                            id: (*id).into(),
                            name: (*name).into(),
                            kind: (*kind).into(),
                            detail: (*detail).into(),
                        })
                        .map_err(|_| bad())?;
                }
                ["E", id, subject, detail, ts] => {
                    let timestamp = ts.parse::<u64>().map_err(|_| bad())?;
                    store
                        .add_event(Event {
                            id: (*id).into(),
                            subject: (*subject).into(),
                            detail: (*detail).into(),
                            timestamp,
                        })
                        .map_err(|_| bad())?;
                }
                _ => return Err(bad()),
            }
        }
        Ok(store)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_supervision(id: &str, name: &str) -> Supervision {
        Supervision {
            id: id.into(),
            name: name.into(),
            kind: "default".into(),
            detail: String::new(),
        }
    }

    #[test]
    fn test_create() {
        let m = S6Supervision::new("S6Supervision");
        assert_eq!(m.name, "S6Supervision");
        assert_eq!(m.supervision_count(), 0);
        assert_eq!(m.event_count(), 0);
    }

    #[test]
    fn test_add_supervision() {
        let mut m = S6Supervision::new("S6Supervision");
        m.add_supervision(sample_supervision("a1", "Alpha"))
            .unwrap();
        assert_eq!(m.supervision_count(), 1);
        assert!(m.get_supervision("a1").is_some());
    }

    #[test]
    fn test_empty_name_rejected() {
        let mut m = S6Supervision::new("S6Supervision");
        assert!(m.add_supervision(sample_supervision("x", "   ")).is_err());
    }

    #[test]
    fn test_duplicate_rejected() {
        let mut m = S6Supervision::new("S6Supervision");
        m.add_supervision(sample_supervision("x", "One")).unwrap();
        assert!(m.add_supervision(sample_supervision("x", "Two")).is_err());
    }

    #[test]
    fn test_event_validation() {
        let mut m = S6Supervision::new("S6Supervision");
        let bad = Event {
            id: "e1".into(),
            subject: "".into(),
            detail: String::new(),
            timestamp: 0,
        };
        assert!(m.add_event(bad).is_err());
        let good = Event {
            id: "e1".into(),
            subject: "boot".into(),
            detail: String::new(),
            timestamp: 1,
        };
        m.add_event(good).unwrap();
        assert_eq!(m.event_count(), 1);
    }
}
