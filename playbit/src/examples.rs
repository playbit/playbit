//! A deliberately small, bundled list. Opening an example uses normal invitation
//! preview, enrollment, authorization and consent; it grants no special access.
use serde::Serialize;

#[derive(Clone, Copy, Serialize)]
pub struct Example {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub invitation: &'static str,
    pub source: &'static str,
}

pub const EXAMPLES: &[Example] = &[];
