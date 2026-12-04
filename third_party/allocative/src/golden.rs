/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(test)]

use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::fmt::Write;
use std::fs;
use std::panic::Location;
use std::sync::{LazyLock, Mutex};

use crate::Allocative;
use crate::FlameGraphBuilder;

const REGENERATE_VAR_NAME: &str = "ALLOCATIVE_REGENERATE_TESTS";

fn golden_header() -> String {
    let at = "@";
    format!(
        "{at}generated\n\
    To regenerate, run:\n\
    ```\n\
    {REGENERATE_VAR_NAME}=1 cargo test -p allocative\n\
    ```\n"
    )
}

fn make_folded<T: Allocative>(value: &T, expected_incomplete: &[&str]) -> String {
    let mut builder = FlameGraphBuilder::default();
    builder.visit_root(value);
    let (folded, warnings) = builder.try_finish_and_write_flame_graph().unwrap();
    let mut actual = Vec::new();
    for warning in warnings.lines() {
        let Some((count, reason)) = warning
            .strip_prefix("Incomplete allocation measurement (")
            .and_then(|warning| warning.split_once("): "))
        else {
            panic!("{warning}");
        };
        assert!(
            count.parse::<usize>().is_ok_and(|count| count != 0),
            "{warning}"
        );
        actual.push(reason);
    }
    let mut expected = expected_incomplete.to_vec();
    expected.sort_unstable();
    assert_eq!(expected, actual, "{warnings}");
    // Because crate name is `allocative_unittest` in fbcode buck2 tests.
    folded.replace("allocative_unittest::", "allocative::")
}

fn make_golden_source(folded: &str) -> String {
    let mut source = String::new();
    for line in golden_header().lines() {
        writeln!(source, "# {line}").unwrap();
    }
    source.push_str(folded);
    source
}

// SVGs are regeneration illustrations, not snapshot assertions.
pub(crate) fn render_svg(folded: &str) -> Option<String> {
    if folded.is_empty() {
        return None;
    }
    let header = golden_header();
    let mut svg = Vec::new();
    let mut options = inferno::flamegraph::Options::default();
    options.deterministic = true;
    options.pretty_xml = true;
    options.count_name = "bytes".to_owned();
    options.name_type = "Frame:".to_owned();
    inferno::flamegraph::from_reader(&mut options, folded.as_bytes(), &mut svg).unwrap();
    Some(
        String::from_utf8(svg)
            .unwrap()
            .replace("<!DOCTYPE", &format!("\n<!--\n{header}-->\n<!DOCTYPE")),
    )
}

fn empty_svg() -> String {
    format!(
        "<!--\n{}-->\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"0\" height=\"0\"/>\n",
        golden_header(),
    )
}

fn type_name_to_path(type_name: &str) -> String {
    let path = type_name.strip_suffix("::Marker").unwrap();
    let path = if let Some(path) = path.strip_prefix("allocative::") {
        path
    } else {
        // In buck2 test crate has suffix `_unittest`.
        path.strip_prefix("allocative_unittest::").unwrap()
    };
    path.replace("::tests::", "_").replace("::", "/")
}

fn regenerates(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new("1"))
}

fn register_path(path: String, caller: &'static Location<'static>) {
    static PATHS: LazyLock<Mutex<HashMap<String, &'static Location<'static>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let other = *PATHS.lock().unwrap().entry(path.clone()).or_insert(caller);
    assert_eq!(other, caller, "golden snapshot path collision: {path}");
}

#[track_caller]
pub(crate) fn golden_test_impl<T: Allocative>(
    value: &T,
    type_name: &str,
    expected_incomplete: &[&str],
) {
    let path = type_name_to_path(type_name);
    register_path(path.clone(), Location::caller());
    let manifest_dir =
        env::var("CARGO_MANIFEST_DIR").expect("`CARGO_MANIFEST_DIR` variable must be set");

    let flamegraph_src_path = format!("{manifest_dir}/src/{path}.src");
    let flamegraph_svg_path = format!("{manifest_dir}/src/{path}.svg");

    let folded = make_folded(value, expected_incomplete);
    let flamegraph = make_golden_source(&folded);
    if regenerates(env::var_os(REGENERATE_VAR_NAME).as_deref()) {
        let flamegraph_svg = render_svg(&folded).unwrap_or_else(empty_svg);
        fs::write(flamegraph_src_path, &flamegraph).unwrap();
        fs::write(flamegraph_svg_path, flamegraph_svg).unwrap();
    } else {
        let expected_flamegraph = fs::read_to_string(flamegraph_src_path)
            .unwrap()
            .replace("\r\n", "\n");
        assert_eq!(expected_flamegraph, flamegraph);
    }
}

macro_rules! golden_test {
    ($expr:expr $(, $reason:literal)* $(,)?) => {{
        struct Marker;
        crate::golden::golden_test_impl($expr, std::any::type_name::<Marker>(), &[$($reason),*]);
    }};
}

pub(crate) use golden_test;

#[test]
fn empty_and_nonempty_golden_rendering() {
    let empty = make_folded(&(), &[]);
    assert!(empty.is_empty());
    assert!(
        make_golden_source(&empty)
            .lines()
            .all(|line| line.starts_with('#'))
    );
    assert!(render_svg(&empty).is_none());
    assert!(empty_svg().contains("width=\"0\""));
    let nonempty = render_svg("leaf 4\n").unwrap();
    assert!(nonempty.contains("<svg"));
    assert!(nonempty.contains("4 bytes"));
}

#[test]
fn false_like_regeneration_values_are_read_only() {
    for value in [None, Some("0"), Some("false"), Some(""), Some("unexpected")] {
        assert!(!regenerates(value.map(OsStr::new)));
    }
    assert!(regenerates(Some(OsStr::new("1"))));
}

#[track_caller]
fn caller() -> &'static Location<'static> {
    Location::caller()
}

#[test]
#[should_panic(expected = "golden snapshot path collision")]
fn reports_colliding_snapshot_names() {
    let a = type_name_to_path("allocative::test_collision::tests::same::Marker");
    let b = type_name_to_path("allocative::test_collision_same::Marker");
    assert_eq!(a, b);
    let first = caller();
    let second = caller();
    register_path(a, first);
    register_path(b, second);
}

#[test]
#[should_panic(expected = "Incorrect size declaration")]
fn folded_output_alone_cannot_accept_an_incorrect_size() {
    struct Invalid;
    impl Allocative for Invalid {
        fn visit<'a, 'b: 'a>(&self, visitor: &'a mut crate::Visitor<'b>) {
            visitor
                .enter(crate::Key::new("parent"), 3)
                .visit_simple(crate::Key::new("leaf"), 4);
        }
    }

    make_folded(&Invalid, &[]);
}
