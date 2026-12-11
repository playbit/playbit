//! Data paired with survey.pbdoc-schema, in schema field order.
use playbit_api::docdb::Doc;

pub fn document() -> Doc {
    let mut doc = Doc::new();
    let instrument = [0x21; 16];
    let observation = [0x41; 16];
    doc.mod_replace_all(b"Survey/0", b"North Ridge field survey");
    let notes = [
        [0; 16].as_slice(),
        b"First light on the ridge.\n",
        &[0; 16],
        b"Clear skies throughout the morning.\n",
    ]
    .concat();
    doc.mod_replace_all(b"Survey/1", &notes);
    doc.mod_replace_all(b"Survey/2", b"NR\x01\x02");
    doc.mod_replace_all(b"Survey/3", [instrument, observation].as_flattened());

    for (instrument, name, trim) in [
        (instrument, "Ridge weather station", -3i8),
        ([0x22; 16], "Alpine wind station overlooking the western ridge", 12),
        ([0x23; 16], "Valley soil probe", 2),
    ] {
        let key = [b"Anon:Instrument/".as_slice(), &instrument, b"/"].concat();
        doc.mod_replace_all(&[key.as_slice(), b"0"].concat(), name.as_bytes());
        let settings = [
            trim.to_le_bytes().as_slice(),
            &(-120i16).to_le_bytes(),
            &(-75_000i32).to_le_bytes(),
            &(-4_500_000_000i64).to_le_bytes(),
            &[7u8],
            &480u16.to_le_bytes(),
            &120_000u32.to_le_bytes(),
            &9_876_543_210u64.to_le_bytes(),
        ]
        .concat();
        doc.mod_set(&key, 0, &settings);
    }
    let observations = [observation, [0x42; 16], [0x43; 16]];
    doc.mod_replace_all(b"Table:Observation/", observations.as_flattened());
    for (observation, (name, low)) in observations.into_iter().zip([
        ("North Ridge lookout", -6i8),
        ("Alpine meadow beside the old survey marker", 12),
        ("Valley floor", 2),
    ]) {
        let key = [b"Table:Observation/".as_slice(), &observation, b"/"].concat();
        let fields = [
            name.as_bytes().to_vec(),
            [low, -2, 3].map(i8::to_le_bytes).as_flattened().to_vec(),
            [-120i16, 265, 490].map(i16::to_le_bytes).as_flattened().to_vec(),
            [-75_000i32, 0, 25_000].map(i32::to_le_bytes).as_flattened().to_vec(),
            [-4_500_000_000i64, 0, 4_500_000_000].map(i64::to_le_bytes).as_flattened().to_vec(),
            vec![68u8, 59, 52],
            [1002u16, 1006, 1008].map(u16::to_le_bytes).as_flattened().to_vec(),
            [75_000u32, 82_000, 91_000].map(u32::to_le_bytes).as_flattened().to_vec(),
            [5_000_000_000u64, 5_100_000_000, 5_200_000_000]
                .map(u64::to_le_bytes)
                .as_flattened()
                .to_vec(),
        ];
        for (i, field) in fields.iter().enumerate() {
            let index = i.to_string();
            doc.mod_replace_all(&[key.as_slice(), index.as_bytes()].concat(), field);
        }
    }
    doc
}
