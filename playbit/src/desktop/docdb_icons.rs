//! Type and field glyphs shared by DocDB's viewer and schema editor.
use crate::{
    docdb_schema::{FieldKind, Mode},
    ui::desktop::{controls::ID_FONT, zoom::length as ui},
};
use gpui::{AnyElement, Hsla, div, prelude::*, svg};

pub(super) enum Icon {
    Asset(&'static str),
    Text(&'static str),
}

impl Icon {
    pub fn for_mode(mode: Mode) -> (Self, &'static str) {
        match mode {
            Mode::Root => (Self::Asset("docdb-root"), "Root type"),
            Mode::Anon => (Self::Asset("entry-type"), "Anonymous type"),
            Mode::Table => (Self::Asset("entry-kv-db"), "Table type"),
        }
    }

    pub fn for_field(kind: FieldKind) -> (Self, &'static str) {
        use FieldKind::*;
        match kind {
            Bytes => (Self::Text("01"), "Bytes"),
            Utf8String => (Self::Text("Aa"), "UTF-8 string"),
            RichTextDocument => (Self::Asset("menu-open-book"), "Rich text document"),
            ListOfLinks => (Self::Asset("docdb-links"), "List of links"),
            I8 => (Self::Text("i8"), "i8"),
            I16 => (Self::Text("i16"), "i16"),
            I32 => (Self::Text("i32"), "i32"),
            I64 => (Self::Text("i64"), "i64"),
            U8 => (Self::Text("u8"), "u8"),
            U16 => (Self::Text("u16"), "u16"),
            U32 => (Self::Text("u32"), "u32"),
            U64 => (Self::Text("u64"), "u64"),
            ListOfI8 => (Self::Text("[i8]"), "List of i8"),
            ListOfI16 => (Self::Text("[i16]"), "List of i16"),
            ListOfI32 => (Self::Text("[i32]"), "List of i32"),
            ListOfI64 => (Self::Text("[i64]"), "List of i64"),
            ListOfU8 => (Self::Text("[u8]"), "List of u8"),
            ListOfU16 => (Self::Text("[u16]"), "List of u16"),
            ListOfU32 => (Self::Text("[u32]"), "List of u32"),
            ListOfU64 => (Self::Text("[u64]"), "List of u64"),
        }
    }

    pub fn element(self, color: Hsla) -> AnyElement {
        match self {
            Self::Asset(path) => {
                svg().path(path).size(ui(16.)).text_color(color).into_any_element()
            }
            Self::Text(text) => div()
                .font_family(ID_FONT)
                .text_size(ui(10.))
                .text_color(color)
                .child(text)
                .into_any_element(),
        }
    }
}
