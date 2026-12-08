use super::*;
use relvar_core::types::{ScalarType, TupleType};
use relvar_storage_core::device::MemBlockDevice;
use tempfile::NamedTempFile;

fn create_test_relation_type() -> RelationType {
    let heading = TupleType::new()
        .with_attribute("id".to_string(), ScalarType::Int)
        .with_attribute("name".to_string(), ScalarType::String);
    RelationType::new(heading)
}

#[test]
fn test_catalog_create_relation() {
    let mut catalog = Catalog::new();
    let rel_type = create_test_relation_type();

    catalog
        .create_relation(
            "employees".to_string(),
            rel_type,
            "employees.heap".to_string(),
        )
        .unwrap();

    assert!(catalog.relation_exists("employees"));
    assert_eq!(catalog.relation_count(), 1);
}

#[test]
fn test_catalog_get_relation() {
    let mut catalog = Catalog::new();
    let rel_type = create_test_relation_type();

    catalog
        .create_relation(
            "employees".to_string(),
            rel_type.clone(),
            "employees.heap".to_string(),
        )
        .unwrap();

    let metadata = catalog.get_relation("employees").unwrap();
    assert_eq!(metadata.relation_type, rel_type);
}

#[test]
fn test_catalog_relation_exists() {
    let mut catalog = Catalog::new();
    let rel_type = create_test_relation_type();

    assert!(!catalog.relation_exists("employees"));

    catalog
        .create_relation(
            "employees".to_string(),
            rel_type,
            "employees.heap".to_string(),
        )
        .unwrap();

    assert!(catalog.relation_exists("employees"));
}

#[test]
fn test_catalog_duplicate_relation() {
    let mut catalog = Catalog::new();
    let rel_type = create_test_relation_type();

    catalog
        .create_relation(
            "employees".to_string(),
            rel_type.clone(),
            "employees.heap".to_string(),
        )
        .unwrap();

    let result = catalog.create_relation(
        "employees".to_string(),
        rel_type,
        "employees2.heap".to_string(),
    );

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        CatalogError::RelationExists(_)
    ));
}

#[test]
fn test_catalog_drop_relation() {
    let mut catalog = Catalog::new();
    let rel_type = create_test_relation_type();

    catalog
        .create_relation(
            "employees".to_string(),
            rel_type,
            "employees.heap".to_string(),
        )
        .unwrap();

    assert_eq!(catalog.relation_count(), 1);

    catalog.drop_relation("employees").unwrap();

    assert_eq!(catalog.relation_count(), 0);
    assert!(!catalog.relation_exists("employees"));
}

#[test]
fn test_catalog_list_relations() {
    let mut catalog = Catalog::new();
    let rel_type = create_test_relation_type();

    catalog
        .create_relation(
            "employees".to_string(),
            rel_type.clone(),
            "employees.heap".to_string(),
        )
        .unwrap();

    catalog
        .create_relation(
            "departments".to_string(),
            rel_type,
            "departments.heap".to_string(),
        )
        .unwrap();

    let mut relations = catalog.list_relations();
    relations.sort();

    assert_eq!(relations, vec!["departments", "employees"]);
}

#[test]
fn test_catalog_save_and_load() {
    let temp_file = NamedTempFile::new().unwrap();
    let path = temp_file.path();

    let rel_type = create_test_relation_type();

    // Create and save catalog
    {
        let mut catalog = Catalog::new();
        catalog
            .create_relation(
                "employees".to_string(),
                rel_type.clone(),
                "employees.heap".to_string(),
            )
            .unwrap();

        catalog
            .create_relation(
                "departments".to_string(),
                rel_type.clone(),
                "departments.heap".to_string(),
            )
            .unwrap();

        catalog.save(path).unwrap();
    }

    // Load catalog
    {
        let catalog = Catalog::load(path).unwrap();
        assert_eq!(catalog.relation_count(), 2);
        assert!(catalog.relation_exists("employees"));
        assert!(catalog.relation_exists("departments"));
    }
}

#[test]
fn test_catalog_get_nonexistent_relation() {
    let catalog = Catalog::new();
    let result = catalog.get_relation("nonexistent");

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        CatalogError::RelationNotFound(_)
    ));
}

fn constrained_catalog() -> Catalog {
    use relvar_core::constraints::{ForeignKey, ForeignKeyConstraints, KeyConstraints, PrimaryKey};
    let mut catalog = Catalog::new();
    for name in ["parents", "children"] {
        catalog
            .create_relation(
                name.to_string(),
                create_test_relation_type(),
                format!("{name}.heap"),
            )
            .unwrap();
    }
    let mut constraints = ConstraintCatalog::new();
    constraints.relvar_mut("parents").keys =
        Some(KeyConstraints::new().with_primary_key(PrimaryKey::new(vec!["id".into()]).unwrap()));
    constraints.relvar_mut("children").foreign_keys =
        Some(ForeignKeyConstraints::new().with_foreign_key(
            ForeignKey::new(vec!["id".into()], "parents".into(), vec!["id".into()]).unwrap(),
        ));
    catalog.set_constraints(constraints).unwrap();
    catalog
}

#[test]
fn test_catalog_constraints_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.db");
    constrained_catalog().save(&path).unwrap();

    let loaded = Catalog::load(&path).unwrap();
    let parents = loaded.constraints().relvar("parents").unwrap();
    assert!(parents.keys.as_ref().unwrap().primary_key().is_some());
    assert!(
        loaded
            .constraints()
            .relvar("children")
            .unwrap()
            .foreign_keys
            .is_some()
    );
}

#[test]
fn test_catalog_without_constraints_field_loads() {
    let loaded = Catalog::from_json(br#"{"relations":{}}"#).unwrap();
    assert!(loaded.constraints().is_empty());
}

#[test]
fn test_catalog_rejects_constraints_on_unknown_relation() {
    let mut catalog = constrained_catalog();
    // Forge a catalog whose constraints outlive a relation.
    catalog.relations.remove("parents");
    let json = serde_json::to_vec(&catalog).unwrap();

    assert!(matches!(
        Catalog::from_json(&json),
        Err(CatalogError::ConstraintOnUnknownRelation(name)) if name == "parents"
    ));
    assert!(matches!(
        Catalog::new().set_constraints(constrained_catalog().constraints().clone()),
        Err(CatalogError::ConstraintOnUnknownRelation(_))
    ));
}

#[test]
fn test_catalog_drop_relation_removes_its_constraints() {
    let mut catalog = constrained_catalog();
    catalog.drop_relation("children").unwrap();

    assert!(catalog.constraints().relvar("children").is_none());
    assert!(catalog.constraints().relvar("parents").is_some());
}

#[test]
fn test_catalog_drop_referenced_relation_is_rejected() {
    let mut catalog = constrained_catalog();

    assert!(matches!(
        catalog.drop_relation("parents"),
        Err(CatalogError::RelationReferenced { relation, referencing })
            if relation == "parents" && referencing == "children"
    ));
    assert!(catalog.relation_exists("parents"));
}

fn assertion_catalog() -> Catalog {
    use relvar_core::constraints::{AssertionCondition, DeclarativeAssertion};
    use relvar_core::query::Query;
    let mut catalog = constrained_catalog();
    let mut constraints = catalog.constraints().clone();
    constraints
        .database_mut()
        .assertions
        .push(DeclarativeAssertion::new(
            "children_have_parents",
            "Every child has a parent",
            AssertionCondition::IsEmpty(
                Query::scan("children").not_matching(Query::scan("parents")),
            ),
        ));
    catalog.set_constraints(constraints).unwrap();
    catalog
}

#[test]
fn test_catalog_assertions_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.db");
    assertion_catalog().save(&path).unwrap();

    let loaded = Catalog::load(&path).unwrap();
    let assertions = &loaded.constraints().database().assertions;
    assert_eq!(assertions.len(), 1);
    assert_eq!(assertions[0].name(), "children_have_parents");
    assert!(loaded.constraints().relvar("parents").is_some());
}

#[test]
fn test_catalog_keeps_the_per_relvar_constraints_in_their_old_shape() {
    // Older versions read `constraints` as a map from relvar name to
    // its constraints; the database-wide section is a separate field.
    let value = serde_json::to_value(assertion_catalog()).unwrap();
    assert!(value["constraints"]["parents"]["keys"].is_object());
    assert_eq!(
        value["database_constraints"]["assertions"][0]["name"],
        "children_have_parents"
    );
}

#[test]
fn test_catalog_without_database_constraints_loads() {
    let value = serde_json::to_value(constrained_catalog()).unwrap();
    assert!(value.get("database_constraints").is_none());

    let loaded = Catalog::from_json(value.to_string().as_bytes()).unwrap();
    assert!(loaded.constraints().database().is_empty());
    assert!(loaded.constraints().relvar("children").is_some());
}

#[test]
fn test_catalog_rejects_assertion_on_unknown_relation() {
    let mut value = serde_json::to_value(assertion_catalog()).unwrap();
    // Forge a catalog whose assertion outlives the relations it reads.
    value["constraints"] = serde_json::json!({});
    let relations = value["relations"].as_object_mut().unwrap();
    relations.remove("parents");

    assert!(matches!(
        Catalog::from_json(value.to_string().as_bytes()),
        Err(CatalogError::ConstraintOnUnknownRelation(name)) if name == "parents"
    ));
}

#[test]
fn test_catalog_drop_relation_referenced_by_assertion_is_rejected() {
    let mut catalog = assertion_catalog();
    let mut constraints = catalog.constraints().clone();
    constraints.remove_relvar("children");
    catalog.set_constraints(constraints).unwrap();

    assert!(matches!(
        catalog.drop_relation("children"),
        Err(CatalogError::RelationReferencedByAssertion { relation, assertion })
            if relation == "children" && assertion == "children_have_parents"
    ));
    assert!(catalog.relation_exists("children"));
}

#[test]
fn test_catalog_save_and_load_on_a_memory_device() {
    let mut device = MemBlockDevice::new();
    constrained_catalog().save_to(&mut device).unwrap();
    let loaded = Catalog::load_from(&mut device).unwrap();
    assert_eq!(loaded.relation_count(), 2);
    assert_eq!(
        loaded.get_relation("parents").unwrap().heap_file,
        "parents.heap"
    );
    assert!(loaded.constraints().relvar("children").is_some());
}

#[test]
fn test_catalog_blank_device_is_an_empty_catalog() {
    let catalog = Catalog::load_from(&mut MemBlockDevice::new()).unwrap();
    assert_eq!(catalog.relation_count(), 0);
}

#[test]
fn test_catalog_later_save_replaces_the_earlier_one() {
    let mut device = MemBlockDevice::new();
    constrained_catalog().save_to(&mut device).unwrap();
    Catalog::new().save_to(&mut device).unwrap();
    assert_eq!(Catalog::load_from(&mut device).unwrap().relation_count(), 0);
}

#[test]
fn test_catalog_empty_file_is_an_empty_catalog() {
    let temp_file = NamedTempFile::new().unwrap();
    let catalog = Catalog::load(temp_file.path()).unwrap();
    assert_eq!(catalog.relation_count(), 0);
}

#[test]
fn test_catalog_missing_file_is_an_io_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        Catalog::load(dir.path().join("nope.db")),
        Err(CatalogError::Io(_))
    ));
}

#[test]
fn test_catalog_damaged_device_is_corrupted() {
    let mut device = MemBlockDevice::new();
    constrained_catalog().save_to(&mut device).unwrap();
    // Damage the JSON the live superblock points at.
    let mut page = [0u8; relvar_storage_core::page::PAGE_SIZE];
    for page_id in 2..device.page_count() {
        device.read_page(page_id, &mut page).unwrap();
        page[0] ^= 0xFF;
        device.write_page(page_id, &page).unwrap();
    }
    assert!(matches!(
        Catalog::load_from(&mut device),
        Err(CatalogError::Corrupted(_))
    ));
}

/// A memory device whose writes fail once `fail` is set.
struct FailingDevice {
    inner: MemBlockDevice,
    fail: bool,
}

impl BlockDevice for FailingDevice {
    type Error = std::io::Error;
    fn read_page(
        &mut self,
        page_id: relvar_storage_core::page::PageId,
        buf: &mut [u8; relvar_storage_core::page::PAGE_SIZE],
    ) -> Result<(), Self::Error> {
        self.inner.read_page(page_id, buf).map_err(|e| match e {})
    }
    fn write_page(
        &mut self,
        page_id: relvar_storage_core::page::PageId,
        buf: &[u8; relvar_storage_core::page::PAGE_SIZE],
    ) -> Result<(), Self::Error> {
        if self.fail {
            return Err(std::io::Error::other("injected write failure"));
        }
        self.inner.write_page(page_id, buf).map_err(|e| match e {})
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush().map_err(|e| match e {})
    }
    fn page_count(&self) -> relvar_storage_core::page::PageId {
        self.inner.page_count()
    }
}

#[test]
fn test_catalog_save_failure_keeps_previous_catalog() {
    let mut device = FailingDevice {
        inner: MemBlockDevice::new(),
        fail: false,
    };
    constrained_catalog().save_to(&mut device).unwrap();
    device.fail = true;
    assert!(matches!(
        Catalog::new().save_to(&mut device),
        Err(CatalogError::Device(_))
    ));
    device.fail = false;
    assert_eq!(Catalog::load_from(&mut device).unwrap().relation_count(), 2);
}

#[test]
fn test_catalog_load_limit() {
    let mut device = MemBlockDevice::new();
    relvar_storage_core::blob::write_blob(&mut device, &[b'a'; 20]).unwrap();
    match Catalog::load_from_with_limit(&mut device, 10) {
        Err(CatalogError::Serialization(msg)) => assert_eq!(msg, "Catalog file too large"),
        other => panic!("Expected Serialization error, got {other:?}"),
    }
}
