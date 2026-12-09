//! `relvar::open_on` runs a persistent database on any block-device
//! provider. With memory devices it also works without `std` (CI runs this
//! file with `--no-default-features --features storage`).

#![cfg(feature = "storage")]

use relvar::constraints::{KeyConstraints, PrimaryKey};
use relvar::provider::MemProvider;
use relvar::{RelationType, ScalarType, TupleType, tuple};

fn emp_type() -> RelationType {
    RelationType::new(
        TupleType::new()
            .with_attribute("id", ScalarType::Int)
            .with_attribute("name", ScalarType::String),
    )
}

#[test]
fn relvars_data_and_keys_survive_reopen_on_memory_devices() {
    let provider = MemProvider::new();
    {
        let mut db = relvar::open_on(provider.clone()).unwrap();
        db.create_relvar("EMP", emp_type()).unwrap();
        db.set_key_constraints(
            "EMP",
            KeyConstraints::new().with_primary_key(PrimaryKey::new(vec!["id".into()]).unwrap()),
        )
        .unwrap();
        db.insert("EMP", tuple! { id: 1i64, name: "Alice" })
            .unwrap();
    }

    let mut db = relvar::open_on(provider).unwrap();
    assert_eq!(db.query("EMP").unwrap().cardinality(), 1);
    // The key came back from the catalog and is still enforced.
    assert!(db.insert("EMP", tuple! { id: 1i64, name: "Bob" }).is_err());
}
