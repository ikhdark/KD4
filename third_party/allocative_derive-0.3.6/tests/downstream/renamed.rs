#![no_std]
#![allow(dead_code, non_upper_case_globals, non_camel_case_types)]

use ::core::sync::atomic::{AtomicUsize, Ordering};
#[cfg(test)]
use ::memory_profile::FlameGraphBuilder;
use ::memory_profile::{Allocative, Visitor};

mod std {}
mod allocative {}
mod core {}
// These spellings affected the original patterns irrespective of the
// generated alias spelling chosen by the repair.
const f1: u8 = 5;
const visitor: u8 = 0;
const __allocative_field_1: u8 = 5;
static __allocative_visitor: u8 = 1;

static CALLBACKS: AtomicUsize = AtomicUsize::new(0);
fn inspect(_: &u8, _: &mut Visitor<'_>) {
    CALLBACKS.fetch_add(1, Ordering::Relaxed);
}
fn f0(value: &u8, v: &mut Visitor<'_>) {
    inspect(value, v);
}
fn __allocative_field_0(value: &u8, v: &mut Visitor<'_>) {
    inspect(value, v);
}

#[derive(Allocative)]
struct Named {
    visitor: u8,
    #[allocative(visit = inspect)]
    inspect: u8,
}
#[derive(Allocative)]
struct Tuple(#[allocative(visit = f0)] u8, u8);
#[derive(Allocative)]
enum Cases<const f0: usize = 3> {
    Unit,
    Named {
        #[allocative(visit = inspect)]
        inspect: u8,
        visitor: u8,
    },
    Tuple(#[allocative(visit = __allocative_field_0)] u8, u8),
    #[allocative(skip)]
    Skip(::std_for_tests::boxed::Box<[u8]>),
}

extern crate std as std_for_tests;

#[derive(Allocative)]
struct RenamedParameter<allocative>(allocative);

#[derive(Allocative)]
struct Mixed<'allocative_a, 'allocative_b, T = u8, const N: usize = 3>(
    T,
    [u8; N],
    #[allocative(skip)] &'allocative_a &'allocative_b u8,
);
#[derive(Allocative)]
#[allocative(skip)]
struct Skipped<const N: usize = 4>([u8; N]);
#[derive(Allocative)]
#[allocative(bound = "")]
struct NoBounds<'allocative_a, 'allocative_b, const N: usize = 7>(
    [u8; N],
    #[allocative(skip)] &'allocative_a &'allocative_b u8,
);
#[derive(Allocative)]
#[allocative(bound = "'allocative_a, 'allocative_b: 'allocative_a, T")]
struct Override<'allocative_a, 'allocative_b: 'allocative_a, T>(
    #[allocative(skip)] &'allocative_a &'allocative_b T,
);

struct NotCopy(u32);
impl Drop for NotCopy {
    fn drop(&mut self) {}
}

#[repr(C, packed)]
#[derive(Allocative)]
struct Packed {
    visitor: u8,
    #[allocative(skip)]
    word: NotCopy,
}
#[repr(C, packed)]
#[derive(Allocative)]
struct PackedTuple(u8, #[allocative(skip)] NotCopy);

#[repr(transparent)]
#[derive(Allocative)]
#[allocative(bound = "")]
struct Text<T: ?Sized = str>(#[allocative(visit = count_dst)] T);
#[derive(Allocative)]
#[allocative(bound = "")]
struct Slice<T: ?Sized = [u8]>(#[allocative(visit = count_dst)] T);
#[derive(Allocative)]
#[allocative(bound = "")]
struct Tail<T: ?Sized>(#[allocative(visit = count_dst)] T);
trait Marker {}
impl Marker for [u8; 5] {}
#[derive(Allocative)]
#[allocative(bound = "")]
struct Object<T: ?Sized + Marker>(#[allocative(visit = count_dst)] T);

fn count_dst<T: ?Sized>(_: &T, _: &mut Visitor<'_>) {
    CALLBACKS.fetch_add(1, Ordering::Relaxed);
}

#[memory_profile::root]
static RENAMED_ROOT: RenamedParameter<u32> = RenamedParameter(1);

#[test]
fn windows_downstream_expansion_and_attribution() {
    let borrowed = &9;
    let mut graph = FlameGraphBuilder::default();
    graph.visit_global_roots();
    graph.visit_root(&Named {
        visitor: 1,
        inspect: 2,
    });
    graph.visit_root(&Tuple(1, 2));
    graph.visit_root(&Cases::<3>::Unit);
    graph.visit_root(&Cases::<3>::Named {
        inspect: 1,
        visitor: 2,
    });
    graph.visit_root(&Cases::<3>::Tuple(1, 2));
    graph.visit_root(&Cases::<3>::Skip(
        ::std_for_tests::vec![0; 19].into_boxed_slice(),
    ));
    graph.visit_root(&Mixed::<u8>(8, [0; 3], &borrowed));
    graph.visit_root(&Skipped::<4>([0; 4]));
    graph.visit_root(&NoBounds::<7>([0; 7], &borrowed));
    graph.visit_root(&Override(&borrowed));
    graph.visit_root(&Packed {
        visitor: 2,
        word: NotCopy(3),
    });
    graph.visit_root(&PackedTuple(2, NotCopy(3)));

    let slice: &Slice<[u8]> = &Slice([1u8; 3]);
    let generic: &Tail<[u8]> = &Tail([1u8; 4]);
    let object: &Object<dyn Marker> = &Object([1u8; 5]);
    // A transparent wrapper has the same layout and metadata as its sole field.
    let text = "native";
    let text = unsafe { &*(text as *const str as *const Text<str>) };
    let mut v = graph.root_visitor();
    slice.visit(&mut v);
    generic.visit(&mut v);
    object.visit(&mut v);
    text.visit(&mut v);
    v.exit();
    let output = graph.finish_and_write_flame_graph();
    assert_eq!(CALLBACKS.load(Ordering::Relaxed), 8);
    for expected in [
        "RenamedParameter<u32>;0;u32 4",
        "::Named;visitor;u8 1",
        "::Packed;visitor;u8 1",
        "::PackedTuple;0;u8 1",
        "::Slice;0 3",
        "::Tail<[u8]>;0 4",
        "::Object<dyn allocative_renamed_fixture::Marker>;0 5",
        "::Text;0 6",
        "::Cases;Named;visitor;u8 1",
        "::Cases;Tuple;1;u8 1",
        "::Cases;Skip ",
    ] {
        assert!(output.contains(expected), "missing {expected}: {output}");
    }
    assert!(!output.contains(";Unit"));
    assert!(!output.contains(";Skip;0"));
    assert!(!output.contains(";word"));
}
