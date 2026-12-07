#![cfg(test)]

use std::io::Cursor;

use crate::ChangeToListOfInteger;
use crate::ChangeToUTF8String;
use crate::Doc;
use crate::RANGE_DATA_LEN;
use crate::RNG;
use crate::RichTextDocument;
use crate::RichTextSpan;
use crate::UUID;
use crate::blob;
use crate::types::Animal;
use crate::types::Change;
use crate::types::ChangeToAnimal;
use crate::types::ChangeToShow;
use crate::types::ChangeToShowTable;
use crate::types::EditBox;
use crate::types::NotebookPage;
use crate::types::NotebookRoot;
use crate::types::Show;
use crate::types::ShowTable;

struct NativeRNG {}

impl RNG for NativeRNG {
    fn secure_random_bytes(&mut self, buf: *mut u8, len: usize) {
        unsafe {
            if libc::getentropy(buf as *mut _, len) != 0 {
                panic!("getentropy failed: {}", std::io::Error::last_os_error());
            }
        }
    }
}

struct Id(u8);
impl RNG for Id {
    fn secure_random_bytes(&mut self, bytes: *mut u8, len: usize) {
        assert_eq!(len, 16);
        unsafe { std::slice::from_raw_parts_mut(bytes, len) }
            .copy_from_slice(&(1u128 << self.0).to_le_bytes());
        self.0 += 1;
    }
}

#[test]
fn resumed_sync_splits_at_whole_transactions_and_retries_identical_packets() {
    let (mut doc, mut rng) = (Doc::new(), Id(0));
    doc.mod_insert(b"tasks", 0, b"one");
    doc.commit_transaction(&mut rng);
    let mut sync = crate::SyncHelper::resume_with_peer_tail(&doc, 1).unwrap();
    doc.mod_insert(b"tasks", 3, b"two");
    doc.commit_transaction(&mut rng);
    doc.mod_insert(b"tasks", 6, b"three");
    let mut expected = Vec::new();
    doc.serialize_history(&mut expected, 1, 2, &mut rng).unwrap();
    assert!(sync.query_bounded(&mut doc, &mut rng, expected.len() - 1).is_err());
    assert_eq!(
        sync.query_bounded(&mut doc, &mut rng, expected.len()).unwrap(),
        Some(expected.clone())
    );
    sync.confirm(false);
    assert_eq!(sync.query_bounded(&mut doc, &mut rng, expected.len()).unwrap(), Some(expected));
    sync.confirm(true);
    let mut last = Vec::new();
    doc.serialize_history(&mut last, 2, 3, &mut rng).unwrap();
    assert_eq!(sync.query(&mut doc, &mut rng), Some(last));
    sync.confirm(true);
    assert!(sync.query(&mut doc, &mut rng).is_none());
}

#[test]
fn tests1() {
    let mut rng = NativeRNG {};

    let mut doc1 = Doc::new();
    doc1.mod_insert(b"obj1", 0, b"apple");
    doc1.mod_insert(b"obj1", 5, b" banana");
    doc1.mod_insert(b"obj2", 0, b"pear");
    doc1.mod_remove(b"obj1", 1, 5);

    let mut buffer = Vec::new();
    let _ = doc1.serialize_history(&mut buffer, 0, doc1.get_history_len(), &mut rng);

    let mut doc2 = Doc::new();
    doc2.mod_insert(b"obj1", 0, b"conflict");
    let mut cursor = Cursor::new(buffer);
    let _ = doc2.import(&mut cursor, &mut rng);

    let mut doc3 = Doc::new();
    let mut buffer = Vec::new();
    let _ = doc1.serialize_all(&mut buffer, &mut rng);
    let mut cursor = Cursor::new(buffer);
    let _ = doc3.import(&mut cursor, &mut rng);

    let mut doc4 = Doc::new();

    let mut buffer = Vec::new();
    let _ = doc2.serialize_history(&mut buffer, 0, doc2.get_history_len(), &mut rng);
    let mut cursor = Cursor::new(buffer);
    let _ = doc1.import(&mut cursor, &mut rng);

    let mut buffer = Vec::new();
    let _ = doc2.serialize_history(&mut buffer, 0, doc2.get_history_len(), &mut rng);
    let mut cursor = Cursor::new(buffer);
    let _ = doc1.import(&mut cursor, &mut rng);

    let mut buffer = Vec::new();
    let _ = doc2.serialize_history(&mut buffer, 0, doc2.get_history_len(), &mut rng);
    let mut cursor = Cursor::new(buffer);
    let _ = doc3.import(&mut cursor, &mut rng);

    let mut buffer = Vec::new();
    let _ = doc1.serialize_all(&mut buffer, &mut rng);
    let mut cursor = Cursor::new(buffer);
    let _ = doc4.import(&mut cursor, &mut rng);
    let mut buffer = Vec::new();
    let _ = doc2.serialize_history(&mut buffer, 0, doc2.get_history_len(), &mut rng);
    let mut cursor = Cursor::new(buffer);
    let _ = doc4.import(&mut cursor, &mut rng);

    print!(
        "{} {}\n{} {}\n{} {}\n{} {}\n",
        String::from_utf8(doc1.get_data(b"obj1").to_vec()).unwrap(),
        String::from_utf8(doc1.get_data(b"obj2").to_vec()).unwrap(),
        String::from_utf8(doc2.get_data(b"obj1").to_vec()).unwrap(),
        String::from_utf8(doc2.get_data(b"obj2").to_vec()).unwrap(),
        String::from_utf8(doc3.get_data(b"obj1").to_vec()).unwrap(),
        String::from_utf8(doc3.get_data(b"obj2").to_vec()).unwrap(),
        String::from_utf8(doc4.get_data(b"obj1").to_vec()).unwrap(),
        String::from_utf8(doc4.get_data(b"obj2").to_vec()).unwrap(),
    );
}

#[test]
fn tests2() {
    let mut rng = NativeRNG {};

    let mut d = Doc::new();
    let animal = Animal::root();
    animal.set_age(&mut d, 10);
    animal.set_weight(&mut d, 200);
    animal.name().set(&mut d, b"Mittens");
    animal.discussion().insert(&mut d, 0, "Likes milk");
    d.commit_transaction(&mut rng); // commit transaction
    println!(
        "{} {} {} {}",
        animal.get_age(&d),
        animal.get_weight(&d),
        str::from_utf8(animal.name().get(&d)).unwrap(),
        animal.discussion().get(&d)
    );
    animal.discussion().remove(&mut d, 1, 2);
    animal.discussion().insert(&mut d, 0, "He is a very good cat");
    animal.name().set(&mut d, b"Adam");
    animal.set_age(&mut d, 500);
    d.commit_transaction(&mut rng); // commit transaction
    animal.discussion().insert(&mut d, 0, "meow ");
    println!(
        "{} {} {} {}",
        animal.get_age(&d),
        animal.get_weight(&d),
        str::from_utf8(animal.name().get(&d)).unwrap(),
        animal.discussion().get(&d)
    );
    d.mod_undo(1, &mut rng);
    println!(
        "{} {} {} {}",
        animal.get_age(&d),
        animal.get_weight(&d),
        str::from_utf8(animal.name().get(&d)).unwrap(),
        animal.discussion().get(&d)
    );
    animal.discussion().remove(&mut d, 0, 5);
    d.commit_transaction(&mut rng); // commit transaction
    d.mod_undo(4, &mut rng);
    println!(
        "{} {} {} {}",
        animal.get_age(&d),
        animal.get_weight(&d),
        str::from_utf8(animal.name().get(&d)).unwrap(),
        animal.discussion().get(&d)
    );
    d.mod_undo(3, &mut rng);
    println!(
        "{} {} {} {}",
        animal.get_age(&d),
        animal.get_weight(&d),
        str::from_utf8(animal.name().get(&d)).unwrap(),
        animal.discussion().get(&d)
    );

    for i in 0..d.get_history_len() {
        println!("======");
        for j in d.read_mod_group(i, &mut rng) {
            println!("(local = {})", j.local);
            let c = Change::decode(&j);
            println!("{:?}", c);
        }
    }

    println!("======");
}

#[test]
fn tests3() {
    let mut rng = NativeRNG {};

    let mut d = Doc::new();
    let root = NotebookRoot::root();
    let id = root.pages().append(&mut d, UUID::generate(&mut rng));
    root.pages().append(&mut d, UUID::generate(&mut rng));
    root.pages().remove(&mut d, 1, 1);
    let page = NotebookPage::from_link(id);
    page.name().set(&mut d, "January 2026");

    for i in 0..d.get_history_len() {
        println!("======");
        for j in d.read_mod_group(i, &mut rng) {
            println!("(local = {})", j.local);
            let c = Change::decode(&j);
            println!("{:?}", c);
        }
    }

    println!("======");
}

#[test]
fn tests5() {
    let mut rng = NativeRNG {};

    for test_index in 0..3 {
        blob::reset();

        let mut d1 = Doc::new();
        let mut d2 = Doc::new();
        let mut d3 = Doc::new();

        let b = Animal::root().discussion();

        b.insert(&mut d1, 0, "abcde");

        for _ in 0..5 {
            d1.sync(&mut rng);
            d2.sync(&mut rng);
            d3.sync(&mut rng);
        }

        b.insert(&mut d1, 0, "x");
        b.insert(&mut d2, 1, "y");
        b.insert(&mut d3, 2, "z");

        for _ in 0..5 {
            d1.sync(&mut rng);
            d2.sync(&mut rng);
        }

        b.insert(&mut d1, 2, "s");
        b.insert(&mut d2, 3, "t");

        for _ in 0..5 {
            if test_index != 0 {
                d1.sync(&mut rng);
            }
            if test_index != 1 {
                d2.sync(&mut rng);
            }
            if test_index != 2 {
                d3.sync(&mut rng);
            }
        }

        for _ in 0..5 {
            d1.sync(&mut rng);
            d2.sync(&mut rng);
            d3.sync(&mut rng);
        }

        assert_eq!(b.get(&d1), b.get(&d2));
        assert_eq!(b.get(&d1), b.get(&d3));
    }
}

#[test]
fn tests7() {
    let mut rng = NativeRNG {};

    let mut d = Doc::new();
    let animal = Animal::root();
    let list = animal.favorite_numbers();
    list.append(&mut d, 10000);
    list.append(&mut d, 20000);
    list.append(&mut d, 30000);
    list.append(&mut d, 40000);
    list.append(&mut d, 50000);
    list.remove(&mut d, 2, 1);
    assert_eq!(list.len(&d), 4);
    assert_eq!(list.get(&d, 0), 10000);
    assert_eq!(list.get(&d, 1), 20000);
    assert_eq!(list.get(&d, 2), 40000);
    assert_eq!(list.get(&d, 3), 50000);

    let mut index = 0;
    for i in 0..d.get_history_len() {
        for j in d.read_mod_group(i, &mut rng) {
            let c = Change::decode(&j);
            let Change::ToRootAnimal(c) = c else {
                panic!();
            };
            let ChangeToAnimal::Update_favorite_numbers(c) = c else {
                panic!();
            };
            if index == 0 {
                let ChangeToListOfInteger::Insert(a, b) = c else {
                    panic!();
                };
                assert_eq!(a, 0);
                assert_eq!(b, 10000);
            } else if index == 1 {
                let ChangeToListOfInteger::Insert(a, b) = c else {
                    panic!();
                };
                assert_eq!(a, 1);
                assert_eq!(b, 20000);
            } else if index == 2 {
                let ChangeToListOfInteger::Insert(a, b) = c else {
                    panic!();
                };
                assert_eq!(a, 2);
                assert_eq!(b, 30000);
            } else if index == 3 {
                let ChangeToListOfInteger::Insert(a, b) = c else {
                    panic!();
                };
                assert_eq!(a, 3);
                assert_eq!(b, 40000);
            } else if index == 4 {
                let ChangeToListOfInteger::Insert(a, b) = c else {
                    panic!();
                };
                assert_eq!(a, 4);
                assert_eq!(b, 50000);
            } else if index == 5 {
                let ChangeToListOfInteger::Remove(a, b) = c else {
                    panic!();
                };
                assert_eq!(a, 2);
                assert_eq!(b, 1);
            }
            index += 1;
        }
    }

    assert_eq!(index, 6);
}

#[test]
fn tests8() {
    {
        let mut d = Doc::new();
        let edit_box = EditBox::root();
        let string = edit_box.text();
        string.set(&mut d, "hello");
        assert_eq!(string.get(&d), "hello");
        string.set(&mut d, "world");
        assert_eq!(string.get(&d), "world");
        string.set(&mut d, "");
        assert_eq!(string.get(&d), "");
    }
    {
        let mut d = Doc::new();
        let edit_box = EditBox::root();
        let string = edit_box.text();
        string.insert(&mut d, 0, "test");
        string.insert(&mut d, 2, "hello");
        string.remove(&mut d, 3, 2);
        assert_eq!(string.get(&d), "tehlost");
    }
}

#[test]
fn tests9() {
    let mut rng = NativeRNG {};

    let mut d = Doc::new();
    let table = ShowTable::root();
    assert_eq!(table.len(&d), 0);
    let x0 = table.add(&mut d, &mut rng);
    let s0 = Show::from_row(x0);
    s0.name().set(&mut d, "Romeo and Juliet");
    let x1 = table.add(&mut d, &mut rng);
    let s1 = Show::from_row(x1);
    s1.name().set(&mut d, "Macbeth");
    let x2 = table.add(&mut d, &mut rng);
    let s2 = Show::from_row(x2);
    s2.name().set(&mut d, "Hamlet");
    assert_eq!(table.len(&d), 3);
    table.remove(&mut d, x1);
    assert_eq!(table.len(&d), 2);
    assert!(table.get(&d, 0) == x0 || table.get(&d, 0) == x2);
    assert!(table.get(&d, 1) == x0 || table.get(&d, 1) == x2);
    assert!(table.get(&d, 0) != table.get(&d, 1));

    for i in 0..d.get_history_len() {
        println!("======");
        for j in d.read_mod_group(i, &mut rng) {
            println!("(local = {})", j.local);
            let c = Change::decode(&j);
            println!("{:?}", c);
        }
    }

    println!("======");

    let mut index = 0;
    for i in 0..d.get_history_len() {
        for j in d.read_mod_group(i, &mut rng) {
            let c = Change::decode(&j);
            if index == 0 {
                let Change::ToTableShow(c) = c else {
                    panic!();
                };
                let ChangeToShowTable::Add(u) = c else {
                    panic!();
                };
                assert_eq!(u, x0);
            } else if index == 1 {
                let Change::ToRowShow(x, c) = c else {
                    panic!();
                };
                let ChangeToShow::Update_name(c) = c else {
                    panic!();
                };
                let ChangeToUTF8String::ReplaceAll(u) = c else {
                    panic!();
                };
                assert_eq!(u, "Romeo and Juliet");
                assert_eq!(x, x0);
            } else if index == 2 {
                let Change::ToTableShow(c) = c else {
                    panic!();
                };
                let ChangeToShowTable::Add(u) = c else {
                    panic!();
                };
                assert_eq!(u, x1);
            } else if index == 3 {
                let Change::ToRowShow(x, c) = c else {
                    panic!();
                };
                let ChangeToShow::Update_name(c) = c else {
                    panic!();
                };
                let ChangeToUTF8String::ReplaceAll(u) = c else {
                    panic!();
                };
                assert_eq!(u, "Macbeth");
                assert_eq!(x, x1);
            } else if index == 4 {
                let Change::ToTableShow(c) = c else {
                    panic!();
                };
                let ChangeToShowTable::Add(u) = c else {
                    panic!();
                };
                assert_eq!(u, x2);
            } else if index == 5 {
                let Change::ToRowShow(x, c) = c else {
                    panic!();
                };
                let ChangeToShow::Update_name(c) = c else {
                    panic!();
                };
                let ChangeToUTF8String::ReplaceAll(u) = c else {
                    panic!();
                };
                assert_eq!(u, "Hamlet");
                assert_eq!(x, x2);
            } else if index == 6 {
                let Change::ToTableShow(c) = c else {
                    panic!();
                };
                let ChangeToShowTable::Remove(u) = c else {
                    panic!();
                };
                assert_eq!(u, 1);
            }
            index += 1;
        }
    }

    assert_eq!(index, 7);
}

#[test]
fn tests10() {
    // The undo wins the overlap with the later style in this history.
    let mut rng = Id(0);

    const KEY_FONT_WEIGHT: u16 = 1;

    let mut doc1 = Doc::new();
    let mut doc2 = Doc::new();
    let mut doc3 = Doc::new();

    doc1.mod_insert(b"obj1", 0, b"apple");
    let mut range_data = [0u8; 16];
    doc1.mod_range(b"obj1", 0, 5, KEY_FONT_WEIGHT, range_data);
    doc1.commit_transaction(&mut rng); // commit transaction
    range_data[0..2].copy_from_slice(&400_u16.to_le_bytes());
    doc1.mod_range(b"obj1", 1, 3, KEY_FONT_WEIGHT, range_data);
    doc1.commit_transaction(&mut rng); // commit transaction
    range_data[0..2].copy_from_slice(&700_u16.to_le_bytes());
    doc1.mod_range(b"obj1", 0, 2, KEY_FONT_WEIGHT, range_data);
    doc1.commit_transaction(&mut rng); // commit transaction
    doc1.mod_undo(1, &mut rng);

    let mut buffer = Vec::new();
    let _ = doc1.serialize_history(&mut buffer, 0, doc1.get_history_len(), &mut rng);
    let mut cursor = Cursor::new(buffer);
    let _ = doc2.import(&mut cursor, &mut rng);

    let mut buffer = Vec::new();
    let _ = doc1.serialize_all(&mut buffer, &mut rng);
    let mut cursor = Cursor::new(buffer);
    let _ = doc3.import(&mut cursor, &mut rng);

    for i in 0..2 {
        let ranges = if i == 0 { &doc2 } else { &doc3 }.get_ranges(b"obj1");
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges[0].offset, 4);
        assert_eq!(ranges[0].count, 1);
        assert_eq!(ranges[0].key, 1);
        assert_eq!(ranges[0].data[0], 0);
        assert_eq!(ranges[1].offset, 0);
        assert_eq!(ranges[1].count, 1);
        assert_eq!(ranges[1].key, 1);
        assert_eq!(ranges[1].data[0], 188);
        assert_eq!(ranges[2].offset, 1);
        assert_eq!(ranges[2].count, 3);
        assert_eq!(ranges[2].key, 1);
        assert_eq!(ranges[2].data[0], 0);
    }

    let mut doc4 = Doc::new();
    doc4.mod_insert(b"obj1", 0, b"apple");
    doc4.commit_transaction(&mut rng);
    range_data[0..2].copy_from_slice(&700_u16.to_le_bytes());
    doc4.mod_range(b"obj1", 1, 3, KEY_FONT_WEIGHT, range_data);
    doc4.commit_transaction(&mut rng);
    doc4.mod_undo(1, &mut rng);
    let ranges = doc4.get_ranges(b"obj1");
    assert_eq!(ranges.len(), 1);
    assert_eq!(ranges[0].offset, 1);
    assert_eq!(ranges[0].count, 3);
    assert_eq!(ranges[0].key, 1);
    assert_eq!(ranges[0].data[0], 0);
}

#[test]
fn tests11() {
    let mut rng = NativeRNG {};

    let mut doc = Doc::new();
    let edit_box = EditBox::root();
    let text = edit_box.rich_text();
    let block_title = UUID::generate(&mut rng);
    let block_paragraph = UUID::generate(&mut rng);
    let block_list_item = UUID::generate(&mut rng);
    text.insert_first_line(&mut doc, block_title);
    let offset = text.get(&doc, 0).storage_start;
    text.insert_text(&mut doc, offset, "hello", &[]);
    let offset = text.get(&doc, 0).storage_start + 5;
    text.insert_text(&mut doc, offset, " world\nthis the first paragraph", &[block_paragraph]);
    let span = RichTextSpan {
        start: text.get(&doc, 1).storage_start + 5,
        end: text.get(&doc, 1).storage_start + 8,
    };
    text.merge_range(&mut doc, span, 100, [1; RANGE_DATA_LEN]);
    let offset = text.get(&doc, 1).storage_start + 5;
    text.insert_text(&mut doc, offset, "is ", &[]);
    print_rich_text_document(&doc, text, block_title, block_paragraph, block_list_item);

    for i in 0..doc.get_history_len() {
        println!("======");
        for j in doc.read_mod_group(i, &mut rng) {
            println!("(local = {})", j.local);
            let c = Change::decode(&j);
            println!("{:?}", c);
        }
    }
}

fn print_rich_text_document(
    doc: &Doc,
    text: RichTextDocument,
    block_title: UUID,
    block_paragraph: UUID,
    block_list_item: UUID,
) {
    println!("----");
    for i in 0..text.len(doc) {
        let block = text.get(doc, i);
        if block.properties_link == block_title {
            println!("[title]");
        } else if block.properties_link == block_paragraph {
            println!("[paragraph]");
        } else if block.properties_link == block_list_item {
            println!("[list item]");
        }
        println!("{}", block.text);
        for j in 0..block.text.len() {
            let mut bold = false;
            for k in &block.ranges {
                if j >= (k.offset as usize) && j < ((k.offset + k.count) as usize) && k.key == 100 {
                    bold = k.data[0] == 1;
                }
            }
            if bold {
                print!("*");
            } else {
                print!(" ");
            }
        }
        println!();
    }
}

mod rebase_tests {
    use crate::{ModGroup, ModKind, Modification, UUID, rebase};

    fn modification(kind: ModKind, offset: u32, count: u32) -> Modification {
        Modification { key_len: 1, offset, count, range_key: 1, kind }
    }

    fn group(id: UUID, entries: &[(u8, Modification)], has_bytes: bool) -> ModGroup {
        let mut group = ModGroup::new_transaction(0);
        group.abstract_id = id;
        group.has_bytes = has_bytes;
        for &(key, modification) in entries {
            group.data.push(key);
            if has_bytes {
                group.data.resize(group.data.len() + modification.has_bytes(), 7);
            }
            group.modifications.push(modification);
        }
        group
    }

    fn apply(bytes: &mut Vec<u8>, m: Modification, value: u8) {
        let offset = m.offset as usize;
        match m.kind {
            ModKind::Insert => {
                bytes.splice(offset..offset, vec![value; m.count as usize]);
            }
            ModKind::Remove => {
                bytes.drain(offset..offset + m.count as usize);
            }
            ModKind::Nop => {}
            _ => panic!("expected a sequence edit"),
        }
    }

    #[test]
    fn sequence_edits_converge_for_both_id_orders_and_payload_modes() {
        for x_kind in [ModKind::Insert, ModKind::Remove] {
            for y_kind in [ModKind::Insert, ModKind::Remove] {
                for x_offset in 0..7 {
                    for y_offset in 0..7 {
                        for x_count in 1..4 {
                            for y_count in 1..4 {
                                let x = modification(x_kind, x_offset, x_count);
                                let y = modification(y_kind, y_offset, y_count);
                                for id in [UUID { p0: 0, p1: 2 }, UUID { p0: 2, p1: 0 }] {
                                    for x_bytes in [false, true] {
                                        for y_bytes in [false, true] {
                                            let mut xg = group(id, &[(b'a', x)], x_bytes);
                                            let mut yg =
                                                group(UUID { p0: 1, p1: 0 }, &[(b'a', y)], y_bytes);
                                            rebase(&mut xg, &mut yg, u32::MAX, None).unwrap();
                                            let mut xy = b"0123456789".to_vec();
                                            let mut yx = xy.clone();
                                            apply(&mut xy, x, b'x');
                                            apply(&mut xy, yg.modifications[0], b'y');
                                            apply(&mut yx, y, b'y');
                                            apply(&mut yx, xg.modifications[0], b'x');
                                            assert_eq!(xy, yx);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn overlapping_ranges_and_scalar_writes_keep_their_conflict_rules() {
        use ModKind::{Insert, Nop, Range, Remove, ReplaceAll, Set};
        let cases = [
            ((Range, 2, 4), (Range, 3, 2), (Range, 2, 1), (Range, 3, 2)),
            ((Range, 3, 2), (Range, 2, 4), (Nop, 3, 16), (Range, 2, 4)),
            ((Range, 2, 4), (Range, 4, 4), (Range, 2, 2), (Range, 4, 4)),
            ((Range, 4, 4), (Range, 2, 4), (Range, 6, 2), (Range, 2, 4)),
            ((Range, 2, 4), (Range, 2, 4), (Nop, 2, 16), (Range, 2, 4)),
            ((Range, 2, 4), (Range, 6, 2), (Range, 2, 4), (Range, 6, 2)),
            ((Range, 2, 4), (Insert, 4, 2), (Range, 2, 6), (Insert, 4, 2)),
            ((Range, 2, 4), (Remove, 3, 2), (Range, 2, 2), (Remove, 3, 2)),
            ((Range, 2, 4), (Remove, 1, 6), (Nop, 2, 16), (Remove, 1, 6)),
            ((Set, 2, 4), (Set, 2, 4), (Nop, 2, 4), (Set, 2, 4)),
            ((ReplaceAll, 0, 4), (ReplaceAll, 0, 2), (Nop, 0, 4), (ReplaceAll, 0, 2)),
        ];
        for (x, y, expected_x, expected_y) in cases {
            for reverse in [false, true] {
                let mut xg =
                    group(UUID { p0: 1, p1: 1 }, &[(b'a', modification(x.0, x.1, x.2))], true);
                let mut yg =
                    group(UUID { p0: 1, p1: 2 }, &[(b'a', modification(y.0, y.1, y.2))], true);
                if reverse {
                    rebase(&mut yg, &mut xg, u32::MAX, None).unwrap();
                } else {
                    rebase(&mut xg, &mut yg, u32::MAX, None).unwrap();
                }
                for (group, expected) in [(xg, expected_x), (yg, expected_y)] {
                    let actual = group.modifications[0];
                    assert_eq!(
                        (actual.kind as u16, actual.offset, actual.count),
                        (expected.0 as u16, expected.1, expected.2)
                    );
                }
            }
        }
    }

    #[test]
    fn a_style_continuation_requires_a_matching_packed_style() {
        use crate::WithBytes;
        for (first, range_key) in [
            (modification(ModKind::Insert, 0, 16), 1), // The preceding payload is text.
            (modification(ModKind::Range, 0, 1), 2),   // The preceding style has key 1.
        ] {
            let mut group = group(UUID::zero(), &[(b't', first)], true);
            group.modifications.push(Modification {
                key_len: 0,
                range_key,
                ..modification(ModKind::Range, 2, 1)
            });
            let mut bytes = Vec::new();
            group.serialize(&mut bytes, WithBytes::AsIs).unwrap();
            assert!(ModGroup::deserialize(&mut bytes.as_slice()).is_err());
        }
    }

    #[test]
    fn packed_keys_skip_payloads_and_only_rebase_matching_objects() {
        use ModKind::{Insert, ReplaceAll, Set};
        for x_bytes in [false, true] {
            for y_bytes in [false, true] {
                let x_id = UUID { p0: 1, p1: 0 };
                let y_id = UUID { p0: 2, p1: 0 };
                let mut xg = group(
                    x_id,
                    &[(b'a', modification(Insert, 0, 2)), (b'b', modification(Set, 0, 3))],
                    x_bytes,
                );
                let mut yg = group(
                    y_id,
                    &[(b'c', modification(ReplaceAll, 0, 5)), (b'a', modification(Insert, 0, 4))],
                    y_bytes,
                );
                let x_data = xg.data.clone();
                let y_data = yg.data.clone();
                rebase(&mut xg, &mut yg, u32::MAX, None).unwrap();
                assert_eq!(xg.modifications[0].offset, 4);
                assert_eq!(xg.modifications[1].kind as u16, Set as u16);
                assert_eq!(yg.modifications[0].kind as u16, ReplaceAll as u16);
                assert_eq!(yg.modifications[1].offset, 0);
                assert_eq!(xg.data, x_data);
                assert_eq!(yg.data, y_data);
                assert_eq!(xg.z_base, UUID::zero().mix(y_id));
                assert_eq!(yg.z_base, UUID::zero().mix(x_id));
            }
        }
    }
}

mod visibility_tests {
    use super::*;
    use crate::{HistoryImport, ModKind, WithBytes};

    const KEY: &[u8] = b"text";
    const ORDERS: [[usize; 3]; 6] =
        [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];

    fn packet(doc: &mut Doc, from: usize, id: u8) -> Vec<u8> {
        let mut bytes = Vec::new();
        doc.serialize_history(&mut bytes, from, doc.get_history_len(), &mut Id(id)).unwrap();
        bytes
    }

    fn replay(packets: &[&[u8]]) -> [Doc; 2] {
        let mut live = Doc::new();
        let mut staged = HistoryImport::default();
        for &p in packets {
            live.import(&mut &p[..], &mut Id(80)).unwrap();
            staged.push(p).unwrap();
        }
        [live, staged.finish().unwrap()]
    }

    #[test]
    fn concurrent_style_writes_converge_per_byte_in_every_delivery_order() {
        let mut base = Doc::new();
        base.mod_insert(KEY, 0, b"abc");
        let base = packet(&mut base, 0, 0);
        let spans = [(0, 1), (0, 2), (0, 3), (1, 1), (1, 2), (2, 1)];
        let changes = [1, 2, 3].map(|id| {
            spans.map(|(offset, count)| {
                let [mut writer, _] = replay(&[&base]);
                writer.mod_range(KEY, offset, count, 0, [id; 16]);
                packet(&mut writer, 1, id)
            })
        });
        for a in 0..spans.len() {
            for b in 0..spans.len() {
                for c in 0..spans.len() {
                    let mut expected = [0; 3];
                    let edits = [a, b, c];
                    for (i, &span) in edits.iter().enumerate() {
                        let (start, count) = spans[span];
                        expected[start as usize..(start + count) as usize].fill(i as u8 + 1);
                    }
                    for order in ORDERS {
                        let [x, y, z] = order.map(|i| &changes[i][edits[i]]);
                        for doc in replay(&[&base, x, y, z]) {
                            let mut actual = [0; 3];
                            for r in doc.get_ranges(KEY) {
                                for byte in &mut actual[r.offset as usize..r.end() as usize] {
                                    assert_eq!(*byte, 0, "overlapping styles on the same key");
                                    *byte = r.data[0];
                                }
                            }
                            assert_eq!(actual, expected, "edits {edits:?}, order {order:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn split_style_keeps_its_payload_on_routes_and_after_reopening() {
        let mut base = Doc::new();
        base.mod_insert(KEY, 0, b"abcdef");
        let base = packet(&mut base, 0, 0);
        let [mut wide, mut narrow] = replay(&[&base]);
        wide.mod_range(KEY, 0, 6, 7, [1; 16]);
        wide.mod_insert(b"other", 0, b"tail");
        let low = packet(&mut wide, 1, 1);
        narrow.mod_range(KEY, 1, 1, 7, [2; 16]);
        narrow.mod_range(KEY, 3, 1, 7, [2; 16]);
        narrow.mod_remove(KEY, 0, 1);
        let high = packet(&mut narrow, 1, 2);
        narrow.import(&mut low.as_slice(), &mut Id(20)).unwrap();

        let group = &narrow.history[2];
        let mut payload = Vec::new();
        wide.history[1].serialize(&mut payload, WithBytes::BytesOnly).unwrap();
        let route = group.clone_removing_bytes();
        let merged = route.clone_merging_bytes(&payload);
        let mut recovered = Vec::new();
        merged.serialize(&mut recovered, WithBytes::BytesOnly).unwrap();
        assert_eq!(recovered, payload);
        let mut history = Vec::new();
        narrow.serialize_history(&mut history, 0, 3, &mut Id(20)).unwrap();
        let mut snapshot = Vec::new();
        narrow.serialize_all(&mut snapshot, &mut Id(20)).unwrap();
        let mut reopened = Doc::new();
        reopened.import(&mut snapshot.as_slice(), &mut Id(20)).unwrap();
        for mut doc in replay(&[&history]).into_iter().chain([reopened]) {
            assert_eq!(doc.get_data(KEY), b"bcdef");
            assert_eq!(doc.get_data(b"other"), b"tail");
            let fragments: Vec<_> = doc
                .read_mod_group(2, &mut Id(20))
                .filter(|e| e.modification.kind == ModKind::Range)
                .map(|e| {
                    assert_eq!((e.object_key, e.bytes), (KEY, &[1; 16][..]));
                    (e.modification.offset, e.modification.count)
                })
                .collect();
            assert_eq!(fragments, [(1, 1), (3, 2)]);
        }
        // A receiver that applied the lower-ID write first can also learn the split route.
        let mut sync_route = Vec::new();
        narrow
            .serialize_history2(
                &mut sync_route,
                2,
                3,
                &mut Id(20),
                &[wide.history[1].abstract_id].into_iter().collect(),
            )
            .unwrap();
        for d in replay(&[&base, &low, &high, &sync_route]) {
            assert_eq!(d.get_history_len(), 3);
        }
    }

    #[test]
    fn redo_restores_only_the_surviving_parts_of_a_split_inverse() {
        let mut doc = Doc::new();
        doc.mod_insert(KEY, 0, b"abcdef");
        doc.mod_range(KEY, 0, 6, 0, [1; 16]);
        doc.commit_transaction(&mut Id(0));
        doc.mod_range(KEY, 0, 6, 0, [2; 16]);
        let initial = packet(&mut doc, 0, 1);
        let [mut peer, _] = replay(&[&initial]);
        peer.mod_range(KEY, 2, 2, 0, [3; 16]);
        peer.mod_range(KEY, 0, 2, 0, [4; 16]);
        let later = packet(&mut peer, 2, 5);
        doc.import(&mut later.as_slice(), &mut Id(20)).unwrap();
        for (index, id, expected) in [(1, 2, 1), (3, 6, 2), (4, 7, 1)] {
            doc.mod_undo(index, &mut Id(id));
            let packet = packet(&mut doc, 0, 20);
            for state in replay(&[&packet]).iter().chain([&doc]) {
                let mut values = [0; 6];
                for r in state.get_ranges(KEY) {
                    values[r.offset as usize..r.end() as usize].fill(r.data[0]);
                }
                assert_eq!(values, [4, 4, 3, 3, expected, expected]);
            }
        }
    }

    #[test]
    fn redo_of_a_rebased_no_op_preserves_later_edits_and_replays() {
        for mixed in [false, true] {
            let mut doc = Doc::new();
            doc.mod_set(b"value", 0, &[7]);
            doc.mod_insert(KEY, 0, b"x");
            doc.commit_transaction(&mut Id(0));
            doc.mod_set(b"value", 0, &[8]);
            doc.mod_range(KEY, 0, 1, 3, [1; 16]);
            if mixed {
                doc.mod_insert(b"other", 0, b"y");
            }
            let initial = packet(&mut doc, 0, 1);
            let [mut peer, _] = replay(&[&initial]);
            peer.mod_set(b"value", 0, &[9]);
            peer.mod_range(KEY, 0, 1, 3, [2; 16]);
            let later = packet(&mut peer, 2, 4);
            doc.import(&mut later.as_slice(), &mut Id(20)).unwrap();
            doc.mod_undo(1, &mut Id(2));
            assert!(doc.get_data(b"other").is_empty());
            doc.mod_undo(3, &mut Id(5));
            let history = packet(&mut doc, 0, 7);
            for d in replay(&[&history]).into_iter().chain([doc]) {
                assert_eq!(d.get_history_len(), 5);
                assert_eq!(d.get_data(b"value"), &[9]);
                assert_eq!(d.get_ranges(KEY)[0].data, [2; 16]);
                assert_eq!(d.get_data(b"other"), if mixed { &b"y"[..] } else { &[] });
            }
        }
    }

    #[test]
    fn hide_preserves_both_insertion_gaps_for_every_delivery_and_id_order() {
        let mut base = Doc::new();
        base.mod_insert(KEY, 0, b"x");
        let base = packet(&mut base, 0, 0);
        for ids in ORDERS {
            let changes = [0, 1, 2].map(|writer| {
                let [mut doc, _] = replay(&[&base]);
                match writer {
                    0 => doc.mod_insert(KEY, 0, b"A"),
                    1 => doc.mod_remove(KEY, 0, 1),
                    _ => doc.mod_insert(KEY, 1, b"C"),
                }
                packet(&mut doc, 1, ids[writer] as u8 + 1)
            });
            for [a, b, c] in ORDERS {
                for doc in replay(&[&base, &changes[a], &changes[b], &changes[c], &changes[b]]) {
                    assert_eq!(doc.get_data(KEY), b"AC");
                    assert_eq!(doc.get_history_len(), 4);
                }
            }
        }
    }

    #[test]
    fn formatting_projects_the_same_way_in_both_orders_of_hide_and_insert() {
        let mut doc = Doc::new();
        doc.mod_insert(KEY, 0, b"abc");
        doc.mod_range(KEY, 1, 2, 0, [5; 16]);
        let base = packet(&mut doc, 0, 0);
        for from in 0..3 {
            for end in from + 1..=3 {
                let [mut del, _] = replay(&[&base]);
                del.mod_remove(KEY, from, end - from);
                let hide = packet(&mut del, 1, 1);
                for pos in 0..=3 {
                    let [mut ins, _] = replay(&[&base]);
                    ins.mod_insert(KEY, pos, b"X");
                    let insert = packet(&mut ins, 1, 2);
                    // Independent oracle: begin with individually styled bytes,
                    // mark the original selection, then insert at its original gap.
                    let mut elems = vec![(b'a', false), (b'b', true), (b'c', true)];
                    let mut hidden: Vec<_> = (0..3).map(|i| (from..end).contains(&i)).collect();
                    elems.insert(pos as usize, (b'X', pos > 1));
                    hidden.insert(pos as usize, from < pos && pos < end);
                    let expected: Vec<_> = elems
                        .into_iter()
                        .zip(hidden)
                        .filter_map(|(elem, hide)| (!hide).then_some(elem))
                        .collect();
                    for order in [[&hide, &insert], [&insert, &hide]] {
                        for doc in replay(&[&base, order[0], order[1]]) {
                            let mut actual: Vec<_> =
                                doc.get_data(KEY).iter().map(|&b| (b, false)).collect();
                            for r in doc.get_ranges(KEY) {
                                assert_eq!((r.key, r.data), (0, [5; 16]));
                                for (_, style) in &mut actual[r.offset as usize..r.end() as usize] {
                                    *style = true;
                                }
                            }
                            assert_eq!(actual, expected, "hide {from}..{end}, insert {pos}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn visible_edits_and_undo_survive_hidden_bytes_and_snapshot_reopen() {
        let mut doc = Doc::new();
        let mut rng = Id(0);
        doc.mod_insert(KEY, 0, b"abcdef");
        doc.mod_range(KEY, 1, 4, 5, [7; 16]);
        doc.commit_transaction(&mut rng);
        doc.mod_remove(KEY, 1, 2);
        doc.commit_transaction(&mut rng);
        assert!(doc.history[1].modifications[0].kind == ModKind::Hide);
        assert_eq!(doc.get_data(KEY), b"adef");
        doc.mod_insert(KEY, 1, b"X");
        doc.mod_range(KEY, 1, 2, 2, [8; 16]);
        doc.mod_remove(KEY, 2, 1);
        doc.commit_transaction(&mut rng);
        let mut snapshot = Vec::new();
        doc.serialize_all(&mut snapshot, &mut rng).unwrap();
        let mut restored = Doc::new();
        restored.import(&mut snapshot.as_slice(), &mut rng).unwrap();
        for d in [&mut doc, &mut restored] {
            assert_eq!(d.get_data(KEY), b"aXef");
            let r = d.get_ranges(KEY).iter().find(|r| r.key == 2).unwrap();
            assert_eq!((r.offset, r.count), (1, 1));
            let events: Vec<_> = d
                .read_mod_group(2, &mut rng)
                .map(|e| (e.modification.kind as u16, e.modification.offset, e.modification.count))
                .collect();
            assert_eq!(events, [(1, 1, 1), (5, 1, 2), (2, 2, 1)]);
        }
        doc.mod_undo(2, &mut rng);
        assert_eq!(doc.get_data(KEY), b"adef");
        doc.mod_undo(1, &mut rng);
        assert_eq!(doc.get_data(KEY), b"abcdef");
        let r = doc.get_ranges(KEY).iter().find(|r| r.key == 5).unwrap();
        assert_eq!((r.offset, r.count), (1, 4));
    }

    #[test]
    fn scalar_undo_restores_the_overwritten_bytes_at_the_object_boundary() {
        let (mut doc, mut rng) = (Doc::new(), Id(0));
        doc.mod_set(b"exact", 0, &[7]);
        doc.mod_set(b"extends", 0, &[1, 7]);
        doc.commit_transaction(&mut rng);
        doc.mod_set(b"exact", 0, &[9]);
        doc.mod_set(b"extends", 1, &[9, 8]);

        doc.mod_undo(1, &mut rng);
        assert_eq!(doc.get_data(b"exact"), &[7]);
        assert_eq!(doc.get_data(b"extends"), &[1, 7, 0]);
        doc.mod_undo(2, &mut rng);
        assert_eq!(doc.get_data(b"exact"), &[9]);
        assert_eq!(doc.get_data(b"extends"), &[1, 9, 8]);
    }

    #[test]
    fn undo_restores_a_fully_hidden_formatting_range() {
        let (mut doc, mut rng) = (Doc::new(), Id(0));
        doc.mod_insert(KEY, 0, b"abc");
        doc.mod_range(KEY, 1, 1, 7, [5; 16]);
        doc.commit_transaction(&mut rng);
        doc.mod_remove(KEY, 1, 1);
        assert_eq!(doc.get_data(KEY), b"ac");
        assert!(doc.get_ranges(KEY).is_empty());
        doc.mod_undo(1, &mut rng);
        assert_eq!(doc.get_data(KEY), b"abc");
        let [r] = doc.get_ranges(KEY) else { panic!("expected one restored style") };
        assert_eq!((r.offset, r.count, r.key, r.data), (1, 1, 7, [5; 16]));
    }

    #[test]
    fn rich_text_blocks_clip_styles_to_each_side_of_a_split() {
        for (original, remove_prefix) in [("ab", 0), ("xab", 1)] {
            let mut doc = Doc::new();
            let text = EditBox::root().rich_text();
            let id = UUID::from_bytes([1; 16]);
            text.insert_first_line(&mut doc, id);
            let start = text.get(&doc, 0).storage_start;
            text.insert_text(&mut doc, start, original, &[]);
            text.merge_range(
                &mut doc,
                RichTextSpan { start, end: start + original.len() },
                7,
                [1; 16],
            );
            text.remove_text(&mut doc, RichTextSpan { start, end: start + remove_prefix });
            text.insert_text(&mut doc, start + 1, "\n", &[id]);
            for (i, expected) in ["a", "b"].into_iter().enumerate() {
                let block = text.get(&doc, i);
                assert_eq!(block.text, expected);
                let [r] = block.ranges.as_slice() else { panic!("expected one block-local style") };
                assert_eq!((r.offset, r.count, r.key, r.data), (0, 1, 7, [1; 16]));
            }
        }
    }

    #[test]
    fn overlapping_hides_require_both_undos() {
        let mut source = Doc::new();
        source.mod_insert(KEY, 0, b"abcd");
        let base = packet(&mut source, 0, 0);
        let [mut a, mut b] = replay(&[&base]);
        a.mod_remove(KEY, 0, 3);
        b.mod_remove(KEY, 1, 3);
        let pa = packet(&mut a, 1, 1);
        let pb = packet(&mut b, 1, 2);
        a.import(&mut pb.as_slice(), &mut Id(10)).unwrap();
        b.import(&mut pa.as_slice(), &mut Id(11)).unwrap();
        assert!(a.get_data(KEY).is_empty());
        a.mod_undo(1, &mut Id(3));
        assert_eq!(a.get_data(KEY), b"a");
        b.mod_undo(1, &mut Id(4));
        assert_eq!(b.get_data(KEY), b"d");
        let undo_a = packet(&mut a, 3, 5);
        let undo_b = packet(&mut b, 3, 6);
        a.import(&mut undo_b.as_slice(), &mut Id(7)).unwrap();
        b.import(&mut undo_a.as_slice(), &mut Id(8)).unwrap();
        assert_eq!(a.get_data(KEY), b"abcd");
        assert_eq!(b.get_data(KEY), b"abcd");
    }

    #[test]
    fn undoing_a_compound_edit_preserves_positions_and_independent_hides() {
        let mut d = Doc::new();
        let mut rng = Id(0);
        d.mod_insert(KEY, 0, b"x");
        d.commit_transaction(&mut rng);
        d.mod_insert(KEY, 1, b"cd");
        d.mod_insert(KEY, 0, b"ab");
        d.mod_insert(KEY, 4, b"!");
        d.commit_transaction(&mut rng);
        assert_eq!(d.get_data(KEY), b"abxc!d");
        d.mod_undo(1, &mut rng);
        assert_eq!(d.get_data(KEY), b"x");
        d.mod_undo(1, &mut rng);
        assert_eq!(d.get_history_len(), 3);
        d.mod_undo(2, &mut rng);
        assert_eq!(d.get_data(KEY), b"abxc!d");
        d.mod_undo(1, &mut rng);
        assert_eq!(d.get_data(KEY), b"x");
    }

    #[test]
    fn snapshot_keeps_materialized_legacy_objects_and_revealed_change_payloads() {
        // Pre-Hide full snapshot with a materialized object and no log or routes.
        let mut old = Vec::new();
        for field in [0xef7c2ea3u32, 1, 4] {
            old.extend(field.to_le_bytes());
        }
        old.extend(KEY);
        old.extend(3u32.to_le_bytes());
        old.extend(b"abc");
        old.extend([0; 28]); // range and route counts, head, history count
        let mut d = Doc::new();
        let mut rng = Id(0);
        d.import(&mut old.as_slice(), &mut rng).unwrap();
        d.mod_remove(KEY, 1, 1);
        d.mod_undo(0, &mut rng);
        let mut snapshot = Vec::new();
        d.serialize_all(&mut snapshot, &mut rng).unwrap();
        let mut restored = Doc::new();
        restored.import(&mut snapshot.as_slice(), &mut rng).unwrap();
        assert_eq!(restored.get_data(KEY), b"abc");
        let edit = restored.read_mod_group(1, &mut rng).next().unwrap();
        assert!(edit.modification.kind == ModKind::Insert);
        assert_eq!((edit.modification.offset, edit.bytes), (1, &b"b"[..]));
    }

    #[test]
    fn old_snapshot_with_mixed_sources_keeps_only_missing_hidden_bytes() {
        // A v2 snapshot with an insertion in the middle of a legacy baseline.
        // Its history also contains a Hide and a formatting range over both.
        let (mut source, mut rng) = (Doc::new(), Id(0));
        let legacy = b"left<>right";
        let mut v1 = Vec::new();
        for word in [0xef7c2ea3u32, 1, KEY.len() as u32] {
            v1.extend(word.to_le_bytes());
        }
        v1.extend(KEY);
        v1.extend((legacy.len() as u32).to_le_bytes());
        v1.extend(legacy);
        v1.extend([0; 28]);
        source.import(&mut v1.as_slice(), &mut rng).unwrap();
        let inserted = b"original insert payload";
        source.mod_insert(KEY, 5, inserted);
        let physical = [b"left<".as_slice(), inserted, b">right"].concat();
        source.mod_range(KEY, 4, inserted.len() as u32 + 2, 7, [3; 16]);
        source.commit_transaction(&mut rng);
        source.mod_remove(KEY, 3, inserted.len() as u32 + 4);
        source.commit_transaction(&mut rng);

        let o = &source.objects[KEY];
        let mut v2 = Vec::new();
        for word in [0xef7c2ea4u32, 1, KEY.len() as u32] {
            v2.extend(word.to_le_bytes());
        }
        v2.extend(KEY);
        v2.extend((physical.len() as u32).to_le_bytes());
        v2.extend(&physical);
        v2.extend(1u32.to_le_bytes());
        let r = o.ranges[0];
        v2.extend(r.offset.to_le_bytes());
        v2.extend(r.count.to_le_bytes());
        v2.extend(r.key.to_le_bytes());
        v2.extend(r.data);
        v2.extend(1u32.to_le_bytes());
        o.hidden.serialize(&mut v2).unwrap();
        v2.extend((source.down.len() as u32).to_le_bytes());
        for group in source.down.values() {
            group.serialize(&mut v2, WithBytes::AsIs).unwrap();
        }
        source.z_head.serialize(&mut v2).unwrap();
        v2.extend((source.history.len() as u32).to_le_bytes());
        for group in &source.history {
            group.serialize(&mut v2, WithBytes::AsIs).unwrap();
            group.serialize_view(&mut v2).unwrap();
        }

        source.mod_undo(1, &mut rng);
        let show = packet(&mut source, 2, 10);
        let mut migrated = Doc::new();
        migrated.import(&mut v2.as_slice(), &mut rng).unwrap();
        assert_eq!(migrated.objects[KEY].data, b"lefight");
        assert!(migrated.get_ranges(KEY).is_empty());
        let mut compact = Vec::new();
        migrated.serialize_all(&mut compact, &mut rng).unwrap();
        assert_eq!(compact.windows(inserted.len()).filter(|s| *s == inserted).count(), 1);
        // Loading into an existing document relocates the insertion references.
        let mut loaded = Doc::new();
        loaded.mod_insert(b"other", 0, b"unrelated previous history");
        loaded.commit_transaction(&mut Id(15));
        loaded.import(&mut compact.as_slice(), &mut rng).unwrap();
        for doc in [&mut migrated, &mut loaded] {
            doc.import(&mut show.as_slice(), &mut rng).unwrap();
            assert_eq!(doc.get_data(KEY), physical);
            let ranges = doc.get_ranges(KEY);
            assert_eq!(ranges.len(), 1);
            assert_eq!(
                (ranges[0].offset, ranges[0].count, ranges[0].data),
                (r.offset, r.count, r.data)
            );
        }
    }

    #[test]
    fn undo_recovers_a_concurrent_insertion_inside_a_fully_hidden_object() {
        let (mut author, mut rng) = (Doc::new(), Id(0));
        let original = vec![b'x'; 32768];
        author.mod_insert(KEY, 0, &original);
        let base = packet(&mut author, 0, 0);
        let [mut peer, _] = replay(&[&base]);
        author.mod_remove(KEY, 0, original.len() as u32);
        let hide = packet(&mut author, 1, 1);
        peer.mod_insert(KEY, 1024, b"new");
        let insert = packet(&mut peer, 1, 2);
        author.import(&mut insert.as_slice(), &mut rng).unwrap();
        assert!(author.objects[KEY].data.is_empty());
        assert!(author.objects[KEY].data.capacity() < original.len());
        let mut compact = Vec::new();
        author.serialize_all(&mut compact, &mut rng).unwrap();
        let mut reopened = Doc::new();
        reopened.import(&mut compact.as_slice(), &mut rng).unwrap();
        author.mod_undo(1, &mut Id(3));
        let show = packet(&mut author, 3, 4);
        reopened.import(&mut show.as_slice(), &mut rng).unwrap();
        let expected = [&original[..1024], b"new", &original[1024..]].concat();
        for doc in replay(&[&base, &insert, &hide, &show]).iter().chain([&reopened, &author]) {
            assert_eq!(doc.get_data(KEY), expected);
        }
    }

    #[test]
    fn invalid_visibility_edit_leaves_the_live_transaction_retryable() {
        let mut d = Doc::new();
        d.mod_insert(KEY, 0, b"abc");
        d.mod_remove(KEY, 0, 1);
        let good = packet(&mut d, 0, 0);
        let mut bad = good.clone();
        let n = bad.len();
        bad[n - 2..].copy_from_slice(&(ModKind::Show as u16).to_le_bytes());
        let mut live = Doc::new();
        assert!(live.import(&mut bad.as_slice(), &mut Id(1)).is_err());
        assert_eq!(live.get_history_len(), 0);
        assert_eq!(live.object_keys().count(), 0);
        live.import(&mut good.as_slice(), &mut Id(1)).unwrap();
        assert_eq!(live.get_data(KEY), b"bc");
    }

    #[test]
    fn legacy_remove_replays_before_new_hides_and_mixed_rebases_fail() {
        let mut doc = Doc::new();
        doc.mod_insert(KEY, 0, b"abcd");
        let base = packet(&mut doc, 0, 0);
        doc.mod_remove(KEY, 1, 1);
        let hide = packet(&mut doc, 1, 1);
        // A legacy Remove had the same wire fields and no payload, with tag 2.
        let mut legacy = hide.clone();
        let n = legacy.len();
        legacy[n - 2..].copy_from_slice(&2u16.to_le_bytes());
        let [mut old, _] = replay(&[&base, &legacy]);
        old.mod_insert(KEY, 1, b"X");
        old.mod_remove(KEY, 2, 1);
        let next = packet(&mut old, 2, 2);
        for d in replay(&[&base, &legacy, &next]) {
            assert_eq!(d.get_data(KEY), b"aXd");
        }
        let [mut other, _] = replay(&[&base]);
        other.mod_remove(KEY, 0, 1);
        other.commit_transaction(&mut Id(3));
        assert!(other.import(&mut legacy.as_slice(), &mut Id(4)).is_err());
        assert_eq!(other.get_data(KEY), b"bcd");
    }
}
