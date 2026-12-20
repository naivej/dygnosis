//! The build interns repeated spellings, descriptions and sets of contexts.
//! Each column has one index per role, in publication order. The details
//! retain that order in independently compressed groups.
use serde::{Deserialize, Serialize};

pub(crate) const BLOCK: usize = 64;

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Directory {
    pub words: Vec<String>,
    pub lists: Vec<Vec<String>>,
    pub name: Vec<u16>,
    pub kind: Vec<u16>,
    pub summary: Vec<u16>,
    pub parent: Vec<Option<u16>>,
    pub contexts: Vec<u16>,
    pub aliases: Vec<u16>,
    pub option: Vec<Option<u16>>,
    pub slot: Vec<Option<u16>>,
    /// Positions whose values lack a description, also in publication order.
    pub missing_descriptions: Vec<usize>,
    /// Compressed byte boundaries including the final end.
    pub offsets: Vec<usize>,
}
