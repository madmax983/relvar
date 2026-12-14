//! Focused insert-path benchmarks for v0.10 "insert/constraint path speed".
//!
//! Exercises the persistent-engine write path (`relvar::open`):
//! single autocommit inserts vs `bulk_insert`, with and without key / CHECK
//! constraints. Used for interleaved before/after A/B.

use criterion::{
    BatchSize, BenchmarkId, Criterion, Throughput, black_box, criterion_group, criterion_main,
};
use relvar::Tuple;
use relvar::constraints::{
    CheckConstraint, CheckConstraints, CmpOp, ConstraintExpression, ForeignKey,
    ForeignKeyConstraints, KeyConstraints, PrimaryKey, ValueOrRef,
};
use relvar::tuple;
use relvar::{PersistentEngine, RelationType, ScalarType, ScalarValue, TupleType};
use std::time::Duration;
use tempfile::TempDir;

type Db = relvar::Database<PersistentEngine>;

fn employee_type() -> RelationType {
    let heading = TupleType::new()
        .with_attribute("emp_id".to_string(), ScalarType::Int)
        .with_attribute("name".to_string(), ScalarType::String)
        .with_attribute("dept_id".to_string(), ScalarType::Int)
        .with_attribute("salary".to_string(), ScalarType::Float);
    RelationType::new(heading)
}

fn make_tuple(i: i64) -> Tuple {
    tuple! {
        emp_id: i,
        name: format!("Employee_{}", i),
        dept_id: i % 10,
        salary: 50000.0 + (i as f64 * 100.0)
    }
}

fn create_db() -> (TempDir, Db) {
    let temp_dir = TempDir::new().unwrap();
    let mut db = relvar::open(temp_dir.path()).unwrap();
    db.create_relvar("EMP", employee_type()).unwrap();
    (temp_dir, db)
}

fn with_pk(db: &mut Db) {
    let pk = PrimaryKey::new(vec!["emp_id".to_string()]).unwrap();
    db.set_key_constraints("EMP", KeyConstraints::new().with_primary_key(pk))
        .unwrap();
}

fn with_check(db: &mut Db) {
    let checks = CheckConstraints::new().with_constraint(CheckConstraint::new(
        "salary_positive",
        "Salary must be positive",
        ConstraintExpression::Cmp {
            left: "salary".to_string(),
            op: CmpOp::Gt,
            right: ValueOrRef::Value(ScalarValue::Float(0.0)),
        },
    ));
    db.set_check_constraints("EMP", checks).unwrap();
}

/// Referenced table for the FK benches: 100 departments.
fn with_fk(db: &mut Db) {
    let dept_heading = TupleType::new().with_attribute("id".to_string(), ScalarType::Int);
    db.create_relvar("DEPT", RelationType::new(dept_heading))
        .unwrap();
    let dept_tuples: Vec<Tuple> = (0..100).map(|i| tuple! { id: i as i64 }).collect();
    db.bulk_insert("DEPT", dept_tuples).unwrap();
    // A foreign key references a declared key of DEPT.
    let dept_pk = PrimaryKey::new(vec!["id".to_string()]).unwrap();
    db.set_key_constraints("DEPT", KeyConstraints::new().with_primary_key(dept_pk))
        .unwrap();
    let fk = ForeignKey::new(
        vec!["dept_id".to_string()],
        "DEPT".to_string(),
        vec!["id".to_string()],
    )
    .unwrap();
    db.set_foreign_key_constraints("EMP", ForeignKeyConstraints::new().with_foreign_key(fk))
        .unwrap();
}

fn make_fk_tuple(i: i64) -> Tuple {
    tuple! {
        emp_id: i,
        name: format!("Employee_{}", i),
        dept_id: i % 100,
        salary: 50000.0 + (i as f64 * 100.0)
    }
}

fn bench_single_inserts(c: &mut Criterion) {
    let mut group = c.benchmark_group("v10_single_inserts");
    group.measurement_time(Duration::from_secs(2));
    group.sample_size(20);
    for count in [20, 100].iter() {
        group.throughput(Throughput::Elements(*count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), count, |b, &count| {
            b.iter_batched(
                create_db,
                |(_temp_dir, mut db)| {
                    for i in 0..count {
                        db.insert("EMP", make_tuple(i)).unwrap();
                    }
                    black_box(db);
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_bulk_insert(c: &mut Criterion) {
    let mut group = c.benchmark_group("v10_bulk_insert");
    group.measurement_time(Duration::from_secs(2));
    group.sample_size(20);
    for count in [20, 100].iter() {
        group.throughput(Throughput::Elements(*count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), count, |b, &count| {
            b.iter_batched(
                create_db,
                |(_temp_dir, mut db)| {
                    let tuples: Vec<_> = (0..count).map(make_tuple).collect();
                    db.bulk_insert("EMP", tuples).unwrap();
                    black_box(db);
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_single_inserts_key(c: &mut Criterion) {
    let mut group = c.benchmark_group("v10_single_inserts_key");
    group.measurement_time(Duration::from_secs(2));
    group.sample_size(20);
    for count in [20, 100].iter() {
        group.throughput(Throughput::Elements(*count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), count, |b, &count| {
            b.iter_batched(
                || {
                    let (t, mut db) = create_db();
                    with_pk(&mut db);
                    (t, db)
                },
                |(_temp_dir, mut db)| {
                    for i in 0..count {
                        db.insert("EMP", make_tuple(i)).unwrap();
                    }
                    black_box(db);
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_bulk_insert_key(c: &mut Criterion) {
    let mut group = c.benchmark_group("v10_bulk_insert_key");
    group.measurement_time(Duration::from_secs(2));
    group.sample_size(20);
    for count in [20, 100].iter() {
        group.throughput(Throughput::Elements(*count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), count, |b, &count| {
            b.iter_batched(
                || {
                    let (t, mut db) = create_db();
                    with_pk(&mut db);
                    (t, db)
                },
                |(_temp_dir, mut db)| {
                    let tuples: Vec<_> = (0..count).map(make_tuple).collect();
                    db.bulk_insert("EMP", tuples).unwrap();
                    black_box(db);
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_single_inserts_check(c: &mut Criterion) {
    let mut group = c.benchmark_group("v10_single_inserts_check");
    group.measurement_time(Duration::from_secs(2));
    group.sample_size(20);
    for count in [20, 100].iter() {
        group.throughput(Throughput::Elements(*count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), count, |b, &count| {
            b.iter_batched(
                || {
                    let (t, mut db) = create_db();
                    with_check(&mut db);
                    (t, db)
                },
                |(_temp_dir, mut db)| {
                    for i in 0..count {
                        db.insert("EMP", make_tuple(i)).unwrap();
                    }
                    black_box(db);
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_single_inserts_fk(c: &mut Criterion) {
    let mut group = c.benchmark_group("v11_single_inserts_fk");
    group.measurement_time(Duration::from_secs(2));
    group.sample_size(20);
    for count in [20, 100].iter() {
        group.throughput(Throughput::Elements(*count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), count, |b, &count| {
            b.iter_batched(
                || {
                    let (t, mut db) = create_db();
                    with_fk(&mut db);
                    (t, db)
                },
                |(_temp_dir, mut db)| {
                    for i in 0..count {
                        db.insert("EMP", make_fk_tuple(i)).unwrap();
                    }
                    black_box(db);
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_bulk_insert_fk(c: &mut Criterion) {
    let mut group = c.benchmark_group("v11_bulk_insert_fk");
    group.measurement_time(Duration::from_secs(2));
    group.sample_size(20);
    for count in [20, 100].iter() {
        group.throughput(Throughput::Elements(*count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), count, |b, &count| {
            b.iter_batched(
                || {
                    let (t, mut db) = create_db();
                    with_fk(&mut db);
                    (t, db)
                },
                |(_temp_dir, mut db)| {
                    let tuples: Vec<_> = (0..count).map(make_fk_tuple).collect();
                    db.bulk_insert("EMP", tuples).unwrap();
                    black_box(db);
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

/// In-memory FK bulk benchmark (v0.11): isolates constraint-evaluation CPU
/// work from persistent-engine fsync noise. `InMemoryEngine::load_relation`
/// clones the referenced relation, so the old per-tuple FK check paid one
/// full clone plus an O(R) scan per tuple; the prepared plan loads once and
/// probes a set.
fn mem_db_with_fk() -> relvar::Database<relvar::InMemoryEngine> {
    mem_db_with_fk_sized(100)
}

/// [`mem_db_with_fk`] with `departments` referenced tuples.
fn mem_db_with_fk_sized(departments: i64) -> relvar::Database<relvar::InMemoryEngine> {
    let mut db = relvar::in_memory();
    db.create_relvar(
        "DEPT",
        RelationType::new(TupleType::new().with_attribute("id".to_string(), ScalarType::Int)),
    )
    .unwrap();
    let dept_tuples: Vec<Tuple> = (0..departments).map(|i| tuple! { id: i }).collect();
    db.bulk_insert("DEPT", dept_tuples).unwrap();
    // A foreign key references a declared key of DEPT.
    let dept_pk = PrimaryKey::new(vec!["id".to_string()]).unwrap();
    db.set_key_constraints("DEPT", KeyConstraints::new().with_primary_key(dept_pk))
        .unwrap();
    db.create_relvar("EMP", employee_type()).unwrap();
    let fk = ForeignKey::new(
        vec!["dept_id".to_string()],
        "DEPT".to_string(),
        vec!["id".to_string()],
    )
    .unwrap();
    db.set_foreign_key_constraints("EMP", ForeignKeyConstraints::new().with_foreign_key(fk))
        .unwrap();
    db
}

fn bench_mem_fk_bulk(c: &mut Criterion) {
    let mut group = c.benchmark_group("v11_mem_fk_bulk");
    group.measurement_time(Duration::from_secs(2));
    group.sample_size(30);
    for count in [20i64, 100] {
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), &count, |b, &count| {
            b.iter_batched(
                mem_db_with_fk,
                |mut db| {
                    let tuples: Vec<Tuple> = (0..count).map(make_fk_tuple).collect();
                    db.bulk_insert("EMP", tuples).unwrap();
                    black_box(db);
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

/// ADR 0005: 20 autocommit single inserts into EMP while DEPT (the
/// referenced relvar) grows. Each insert used to load and scan DEPT, so the
/// cost grew with it; with the key-index probe it should stay flat.
fn bench_mem_fk_single_by_referenced_size(c: &mut Criterion) {
    let mut group = c.benchmark_group("v12_mem_fk_single_by_referenced_size");
    group.measurement_time(Duration::from_secs(2));
    group.sample_size(20);
    for departments in [100i64, 1_000, 10_000] {
        group.throughput(Throughput::Elements(20));
        group.bench_with_input(
            BenchmarkId::from_parameter(departments),
            &departments,
            |b, &departments| {
                b.iter_batched(
                    || {
                        let mut db = mem_db_with_fk_sized(departments);
                        // Warm the key index as a long-lived database has.
                        db.insert("EMP", make_fk_tuple(1_000_000)).unwrap();
                        db
                    },
                    // Returned, not dropped here: dropping a database with
                    // a large DEPT would swamp the inserts being measured.
                    |mut db| {
                        for i in 0..20 {
                            db.insert("EMP", make_fk_tuple(i)).unwrap();
                        }
                        black_box(db)
                    },
                    BatchSize::SmallInput,
                );
            },
        );
    }
    group.finish();
}

/// [`mem_db_with_fk_sized`] (100 departments) with `employees` employees,
/// all in departments 0..50, so departments 50..100 are unreferenced.
fn mem_db_with_employees(employees: i64) -> relvar::Database<relvar::InMemoryEngine> {
    let mut db = mem_db_with_fk_sized(100);
    let tuples: Vec<Tuple> = (0..employees).map(|i| make_referencing(i, 50)).collect();
    db.bulk_insert("EMP", tuples).unwrap();
    db
}

fn make_referencing(i: i64, departments: i64) -> Tuple {
    tuple! {
        emp_id: i,
        name: format!("Employee_{}", i),
        dept_id: i % departments,
        salary: 50000.0 + (i as f64 * 100.0)
    }
}

/// Deletes 10 unreferenced departments, one autocommit `delete` each.
fn delete_ten_departments<E: relvar::StorageEngine>(db: &mut relvar::Database<E>) {
    for dept in 50..60i64 {
        db.delete("DEPT", |t| t.get("id") == Some(&ScalarValue::Int(dept)))
            .unwrap();
    }
}

/// ADR 0009: 10 autocommit deletes from DEPT (the referenced relvar) while
/// EMP (the referencing relvar) grows. Each delete used to load and scan
/// EMP to look for orphans; with the reference entry it reads the set of
/// referenced departments instead, so the cost should not grow with EMP.
fn bench_mem_delete_referenced_by_referencing_size(c: &mut Criterion) {
    let mut group = c.benchmark_group("v13_mem_delete_referenced_by_referencing_size");
    group.measurement_time(Duration::from_secs(2));
    group.sample_size(20);
    for employees in [1_000i64, 10_000, 100_000] {
        group.throughput(Throughput::Elements(10));
        group.bench_with_input(
            BenchmarkId::from_parameter(employees),
            &employees,
            |b, &employees| {
                b.iter_batched(
                    || {
                        let mut db = mem_db_with_employees(employees);
                        // Warm the index as a long-lived database has.
                        db.delete("DEPT", |_| false).unwrap();
                        db
                    },
                    // Returned, not dropped here: dropping a large EMP would
                    // swamp the deletes being measured.
                    |mut db| {
                        delete_ten_departments(&mut db);
                        black_box(db)
                    },
                    BatchSize::LargeInput,
                );
            },
        );
    }
    group.finish();
}

/// [`bench_mem_delete_referenced_by_referencing_size`] on the persistent
/// engine.
fn bench_delete_referenced_by_referencing_size(c: &mut Criterion) {
    let mut group = c.benchmark_group("v13_delete_referenced_by_referencing_size");
    group.measurement_time(Duration::from_secs(5));
    group.sample_size(10);
    for employees in [1_000i64, 10_000] {
        group.throughput(Throughput::Elements(10));
        group.bench_with_input(
            BenchmarkId::from_parameter(employees),
            &employees,
            |b, &employees| {
                b.iter_batched(
                    || {
                        let (dir, mut db) = create_db();
                        with_fk(&mut db);
                        let tuples: Vec<Tuple> =
                            (0..employees).map(|i| make_referencing(i, 50)).collect();
                        db.bulk_insert("EMP", tuples).unwrap();
                        db.delete("DEPT", |_| false).unwrap();
                        (dir, db)
                    },
                    |(dir, mut db)| {
                        delete_ten_departments(&mut db);
                        black_box((dir, db))
                    },
                    BatchSize::PerIteration,
                );
            },
        );
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_single_inserts,
    bench_bulk_insert,
    bench_single_inserts_key,
    bench_bulk_insert_key,
    bench_single_inserts_check,
    bench_single_inserts_fk,
    bench_bulk_insert_fk,
    bench_mem_fk_bulk,
    bench_mem_fk_single_by_referenced_size,
    bench_mem_delete_referenced_by_referencing_size,
    bench_delete_referenced_by_referencing_size,
);
criterion_main!(benches);
