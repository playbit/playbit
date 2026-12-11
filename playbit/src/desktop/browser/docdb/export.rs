//! Export the immutable, schema-interpreted snapshot, including records outside the current page.
use super::*;
use crate::docdb_schema::FieldKind;
use std::io::{self, BufWriter, Write};

fn rich_blocks(mut data: &[u8]) -> impl Iterator<Item = io::Result<(RecordId, &str)>> {
    std::iter::from_fn(move || {
        if data.is_empty() {
            return None;
        }
        let block = std::mem::take(&mut data);
        Some((|| {
            let (id, rest) = block
                .split_first_chunk::<16>()
                .ok_or_else(|| io::Error::other("Incomplete rich text properties."))?;
            let end = rest
                .iter()
                .position(|b| *b == b'\n')
                .ok_or_else(|| io::Error::other("Incomplete rich text block."))?;
            let text = std::str::from_utf8(&rest[..end]).map_err(io::Error::other)?;
            data = &rest[end + 1..];
            Ok((*id, text))
        })())
    })
}

impl Document {
    pub(super) fn field_text(
        &self,
        i: usize,
        id: Option<RecordId>,
        f: usize,
    ) -> io::Result<String> {
        let data = self.field_data(i, id, f);
        if self.schema[i].fields[f].kind == FieldKind::Utf8String {
            return std::str::from_utf8(data).map(str::to_owned).map_err(io::Error::other);
        }
        let mut text = String::new();
        for block in rich_blocks(data) {
            text.push_str(block?.1);
            text.push('\n');
        }
        Ok(text)
    }

    pub(super) fn write_json(&self, out: &mut impl Write) -> io::Result<()> {
        out.write_all(b"{\n  \"schema\": ")?;
        serde_json::to_writer_pretty(&mut *out, &self.schema)?;
        write!(out, ",\n  \"cached\": {},\n  \"types\": [", self.cached)?;
        for (i, decl) in self.schema.iter().enumerate() {
            if i != 0 {
                out.write_all(b",")?;
            }
            out.write_all(b"\n    {\"name\": ")?;
            serde_json::to_writer(&mut *out, &decl.name)?;
            out.write_all(b", \"records\": [")?;
            let mut keys = std::collections::HashSet::new();
            if decl.fields.iter().any(|field| !keys.insert(&field.key)) {
                return Err(io::Error::other(format!("Duplicate field name in {}.", decl.name)));
            }
            for row in 0..self.record_count(i) {
                if row != 0 {
                    out.write_all(b",")?;
                }
                out.write_all(b"\n      {")?;
                let id = self.record_id(i, row);
                if let Some(id) = id {
                    write!(out, "\"id\": \"{}\", ", crate::identifier::encode(&id))?;
                }
                out.write_all(b"\"fields\": {")?;
                for (f, field) in decl.fields.iter().enumerate() {
                    if f != 0 {
                        out.write_all(b", ")?;
                    }
                    serde_json::to_writer(&mut *out, &field.key)?;
                    out.write_all(b": ")?;
                    self.write_json_field(i, id, f, out)?;
                }
                out.write_all(b"}}")?;
            }
            out.write_all(b"]}")?;
        }
        out.write_all(b"\n  ]\n}\n")
    }

    fn write_json_field(
        &self,
        i: usize,
        id: Option<RecordId>,
        f: usize,
        out: &mut impl Write,
    ) -> io::Result<()> {
        if let Some(number) = self.scalar(i, id, f) {
            return out.write_all(number.as_bytes());
        }
        let data = self.field_data(i, id, f);
        match self.schema[i].fields[f].kind {
            FieldKind::Utf8String => {
                serde_json::to_writer(out, std::str::from_utf8(data).map_err(io::Error::other)?)?
            }
            FieldKind::Bytes => serde_json::to_writer(out, data)?,
            FieldKind::RichTextDocument => {
                out.write_all(b"[")?;
                for (n, block) in rich_blocks(data).enumerate() {
                    if n != 0 {
                        out.write_all(b",")?;
                    }
                    let (properties, text) = block?;
                    #[derive(serde::Serialize)]
                    struct Block<'a> {
                        properties: Option<String>,
                        text: &'a str,
                    }
                    serde_json::to_writer(
                        &mut *out,
                        &Block {
                            properties: (properties != [0; 16])
                                .then(|| crate::identifier::encode(&properties)),
                            text,
                        },
                    )?;
                }
                out.write_all(b"]")?;
            }
            FieldKind::ListOfLinks => {
                let links =
                    self.links(i, id, f).map_err(|err| io::Error::other(err.to_string()))?;
                out.write_all(b"[")?;
                for (n, link) in links.iter().enumerate() {
                    if n != 0 {
                        out.write_all(b",")?;
                    }
                    serde_json::to_writer(&mut *out, &crate::identifier::encode(link))?;
                }
                out.write_all(b"]")?;
            }
            kind => {
                let width = document::width(kind);
                if !data.len().is_multiple_of(width) {
                    return Err(io::Error::other("Incomplete integer list."));
                }
                out.write_all(b"[")?;
                for (n, bytes) in data.chunks_exact(width).enumerate() {
                    if n != 0 {
                        out.write_all(b",")?;
                    }
                    out.write_all(document::integer(kind, bytes, 0).as_bytes())?;
                }
                out.write_all(b"]")?;
            }
        }
        Ok(())
    }
}

impl Viewer {
    pub(super) fn export_json(&mut self, cx: &mut Context<Self>) {
        let Some(doc) = self.document.clone() else { return };
        if self.exporting {
            return;
        }
        self.exporting = true;
        let snapshot = Arc::downgrade(&doc);
        let current = move |v: &Viewer, cx: &App| {
            v.is_current(cx)
                && v.document.as_ref().is_some_and(|d| Weak::ptr_eq(&Arc::downgrade(d), &snapshot))
        };
        let directory = dirs::download_dir().unwrap_or_else(std::env::temp_dir);
        let picker = cx.prompt_for_new_path(&directory, Some("document.json"));
        let executor = cx.background_executor().clone();
        cx.spawn(async move |owner, cx| {
            let result: io::Result<()> = async {
                let Some(path) =
                    picker.await.map_err(io::Error::other)?.map_err(io::Error::other)?
                else {
                    return Ok(());
                };
                if !owner.read_with(cx, |v, cx| current(v, cx)).unwrap_or(false) {
                    return Ok(());
                }
                let (staged, path) = executor
                    .spawn(async move {
                        let mut staged = tempfile::NamedTempFile::new_in(
                            path.parent()
                                .ok_or_else(|| io::Error::other("Invalid destination."))?,
                        )?;
                        let mut writer = BufWriter::new(staged.as_file_mut());
                        doc.write_json(&mut writer)?;
                        writer.flush()?;
                        drop(writer);
                        io::Result::Ok((staged, path))
                    })
                    .await?;
                if owner.read_with(cx, |v, cx| current(v, cx)).unwrap_or(false) {
                    executor.spawn(async move { staged.persist(path) }).await?;
                }
                Ok(())
            }
            .await;
            let _ = owner.update(cx, |v, cx| {
                v.exporting = false;
                if current(v, cx)
                    && let Err(error) = result
                {
                    v.error = Some(format!("Could not export JSON. {error}"));
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}
