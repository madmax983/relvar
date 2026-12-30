//! Write-path benchmarks for ADR 0011 (commit by the log alone, redo at
//! recovery) and ADR 0012 (statements cost what they change).
//!
//! Every benchmark runs on `relvar::open` (files on disk) against EMP, a
//! relvar with a primary key and `SIZE` tuples, unless it says otherwise.
//! Used for before/after comparison:
//! `cargo bench -p relvar --bench write_path`.

use criterion::{BatchSize, Criterion, Throughput, black_box, criterion_group, criterion_main};
use relvar::constraints::{KeyConstraints, PrimaryKey};
use relvar::{PersistentEngine, RelationType, ScalarType, ScalarValue, Tuple, TupleType, tuple};
use std::cell::RefCell;
use std::time::Duration;
use tempfile::TempDir;

type Db = relvar::Database<PersistentEngine>;

const SIZE: i64 = 10_000;

fn employee(id: i64) -> Tuple {
    tuple! {
        emp_id: id,
        name: format!("Employee_{id}"),
        dept_id: id % 100,
        salary: 50_000.0 + id as f64
    }
}

fn is_employee(tuple: &Tuple, id: i64) -> bool {
    tuple.get_typed::<i64>("emp_id") == Some(id)
}

/// EMP with the employees `0..size`.
fn database(size: i64) -> (TempDir, Db) {
    let dir = TempDir::new().unwrap();
    let mut db = relvar::open(dir.path()).unwrap();
    let heading = TupleType::new()
        .with_attribute("emp_id", ScalarType::Int)
        .with_attribute("name", ScalarType::String)
        .with_attribute("dept_id", ScalarType::Int)
        .with_attribute("salary", ScalarType::Float);
    db.create_relvar("EMP", RelationType::new(heading)).unwrap();
    let key = PrimaryKey::new(vec!["emp_id".to_string()]).unwrap();
    db.set_key_constraints("EMP", KeyConstraints::new().with_primary_key(key))
        .unwrap();
    db.bulk_insert("EMP", (0..size).map(employee).collect())
        .unwrap();
    (dir, db)
}

/// One insert, committed durably on its own.
fn bench_autocommit_insert(c: &mut Criterion) {
    let (_dir, mut db) = database(SIZE);
    let mut next = SIZE;
    c.bench_function("write_path/autocommit_insert", |b| {
        b.iter_batched(
            || {
                next += 1;
                employee(next)
            },
            |tuple| db.insert("EMP", black_box(tuple)).unwrap(),
            BatchSize::SmallInput,
        );
    });
}

/// A transaction of 100 inserts.
fn bench_transaction_insert(c: &mut Criterion) {
    let (_dir, mut db) = database(SIZE);
    let mut next = SIZE;
    let mut group = c.benchmark_group("write_path");
    group.throughput(Throughput::Elements(100));
    group.bench_function("transaction_of_100_inserts", |b| {
        b.iter_batched(
            || {
                next += 100;
                (next..next + 100).map(employee).collect::<Vec<_>>()
            },
            |tuples| {
                db.begin().unwrap();
                for tuple in tuples {
                    db.insert("EMP", tuple).unwrap();
                }
                db.commit().unwrap();
            },
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

/// Loading `SIZE` tuples into an empty relvar as one statement.
fn bench_bulk_load(c: &mut Criterion) {
    let mut group = c.benchmark_group("write_path");
    group.throughput(Throughput::Elements(SIZE as u64));
    group.bench_function("bulk_load_10000", |b| {
        b.iter_batched(
            || (database(0), (0..SIZE).map(employee).collect::<Vec<_>>()),
            |((dir, mut db), tuples)| {
                db.bulk_insert("EMP", tuples).unwrap();
                (dir, db)
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

/// Changing, and removing, one tuple of `SIZE`.
fn bench_point_change(c: &mut Criterion) {
    let (_dir, mut db) = database(SIZE);
    let mut round = 0;
    c.bench_function("write_path/point_update", |b| {
        b.iter(|| {
            round += 1;
            db.update(
                "EMP",
                |tuple| is_employee(tuple, round % SIZE),
                |tuple| {
                    let mut raised = tuple.clone();
                    raised
                        .set("salary".to_string(), ScalarValue::Float(round as f64))
                        .unwrap();
                    raised
                },
            )
            .unwrap()
        });
    });
    // An untimed insert adds the tuple that the next delete removes, so every
    // delete finds one tuple among `SIZE`.
    let db = RefCell::new(db);
    let mut id = SIZE;
    c.bench_function("write_path/point_delete", |b| {
        b.iter_batched(
            || {
                id += 1;
                db.borrow_mut().insert("EMP", employee(id)).unwrap();
                id
            },
            |id| {
                let deleted = db
                    .borrow_mut()
                    .delete("EMP", |tuple| is_employee(tuple, id))
                    .unwrap();
                assert_eq!(deleted, 1);
            },
            BatchSize::PerIteration,
        );
    });
}

/// Beginning and committing a transaction that does nothing.
fn bench_empty_transaction(c: &mut Criterion) {
    let (_dir, mut db) = database(SIZE);
    c.bench_function("write_path/empty_transaction", |b| {
        b.iter(|| {
            db.begin().unwrap();
            db.commit().unwrap();
        });
    });
}

/// Opening a database whose log holds `SIZE` committed inserts that no
/// checkpoint followed.
fn bench_reopen(c: &mut Criterion) {
    c.bench_function("write_path/reopen_after_10000_inserts", |b| {
        b.iter_batched(
            || database(SIZE).0,
            |dir| {
                let db = relvar::open(dir.path()).unwrap();
                (dir, db)
            },
            BatchSize::PerIteration,
        );
    });
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(10)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(3));
    targets =
        bench_autocommit_insert,
        bench_transaction_insert,
        bench_bulk_load,
        bench_point_change,
        bench_empty_transaction,
        bench_reopen
}
criterion_main!(benches);
