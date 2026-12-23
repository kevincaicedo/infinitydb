//! Nanoseconds an operation: batches of one point, two legs of the same work
//! in the order A B B A, so a drift falls on both.

use std::time::Instant;

use inf_doc::path::EntryMeter;

use crate::points::{Point, specs};
use crate::reading::{PLANT_EVERY, Plant, Reading, Unit, Work, judge};

const REPLICATES: usize = 5;
const BATCH_NS: u128 = 20_000_000;

pub fn readings() -> Vec<Reading> {
    let read = |spec| {
        let point = Point::build(spec);
        let work = Work::of(&point);
        let [a, b] = legs(&point, false);
        let cost = judge(Unit::Nanoseconds, &a, &b);
        Reading { spec, text_bytes: point.text_bytes, tape_bytes: point.tape_bytes, work, cost }
    };
    specs().into_iter().map(read).collect()
}

pub fn plants() -> Vec<Plant> {
    let point = Point::build(specs()[0]);
    let [a, b] = legs(&point, true);
    let said = judge(Unit::Nanoseconds, &a, &b).map_or_else(|why| why, |_| String::new());
    vec![Plant { name: "a leg a twentieth slower", seen: !said.is_empty(), said }]
}

fn legs(point: &Point, planted: bool) -> [Vec<f64>; 2] {
    let mut operations = 1;
    while batch(point, operations, false).0 < BATCH_NS {
        operations *= 2;
    }
    let mut samples = [Vec::new(), Vec::new()];
    for _ in 0..REPLICATES {
        for leg in [0, 1, 1, 0] {
            let (elapsed_ns, sum) = batch(point, operations, planted && leg == 1);
            assert_eq!(sum, point.expected.wrapping_mul(operations), "a batch did its work");
            samples[leg].push(elapsed_ns as f64 / operations as f64);
        }
    }
    samples
}

fn batch(point: &Point, operations: u64, slower: bool) -> (u128, u64) {
    let mut sum = 0u64;
    let began = Instant::now();
    for operation in 0..operations {
        sum = sum.wrapping_add(point.run(&mut EntryMeter::new()).digest);
        if slower && operation % PLANT_EVERY == 0 {
            std::hint::black_box(point.run(&mut EntryMeter::new()));
        }
    }
    (began.elapsed().as_nanos(), sum)
}
