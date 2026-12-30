//! Read-path benchmarks for ADR 0013 (a relvar's current value stays in
//! memory between statements) and ADR 0014 (tuples store values by position).
//!
//! Both run on `relvar::open` (files on disk) against EMP, a relvar of
//! `SIZE` tuples. Used for before/after comparison:
//! `cargo bench -p relvar --bench read_path`.

use criterion::{BatchSize, Criterion, Throughput, black_box, criterion_group, criterion_main};
use relvar::{PersistentEngine, RelationType, ScalarType, TupleType, tuple};
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;

type Db = relvar::Database<PersistentEngine>;

const SIZE: i64 = 10_000;

fn open(dir: &Path) -> Db {
    relvar::open(dir).unwrap()
}

/// A database with the employees `0..SIZE`.
fn database() -> TempDir {
    let dir = TempDir::new().unwrap();
    let mut db = open(dir.path());
    let heading = TupleType::new()
        .with_attribute("emp_id", ScalarType::Int)
        .with_attribute("name", ScalarType::String)
        .with_attribute("dept_id", ScalarType::Int)
        .with_attribute("salary", ScalarType::Float);
    db.create_relvar("EMP", RelationType::new(heading)).unwrap();
    let employee = |id: i64| {
        tuple! {
            emp_id: id,
            name: format!("Employee_{id}"),
            dept_id: id % 100,
            salary: 50_000.0 + id as f64
        }
    };
    db.bulk_insert("EMP", (0..SIZE).map(employee).collect())
        .unwrap();
    dir
}

/// The first read of EMP after opening the database: every tuple is decoded
/// from the heap.
fn bench_first_query(c: &mut Criterion) {
    let dir = database();
    let mut group = c.benchmark_group("read_path");
    group.throughput(Throughput::Elements(SIZE as u64));
    group.bench_function("first_query_10000", |b| {
        b.iter_batched(
            || open(dir.path()),
            |db| {
                let value = db.query("EMP").unwrap();
                (db, value)
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

/// Reading EMP again when nothing changed it.
fn bench_repeated_query(c: &mut Criterion) {
    let dir = database();
    let db = open(dir.path());
    db.query("EMP").unwrap();
    c.bench_function("read_path/repeated_query_10000", |b| {
        b.iter_batched(
            || "EMP",
            |name| db.query(black_box(name)).unwrap(),
            BatchSize::SmallInput,
        );
    });
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(3));
    targets = bench_first_query, bench_repeated_query
}
criterion_main!(benches);
