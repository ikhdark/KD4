#![allow(dead_code)]

use allocative::Allocative;

#[derive(Allocative)]
#[allocative(visit = ignored)]
struct TypeVisit;

#[derive(Allocative)]
enum VariantBound {
    #[allocative(bound = "")]
    Value(u8),
}

#[derive(Allocative)]
enum VariantVisit {
    #[allocative(visit = ignored)]
    Value,
}

#[derive(Allocative)]
struct FieldBound(#[allocative(bound = "")] u8);

#[derive(Allocative)]
#[allocative(skip)]
struct NestedFieldBound(#[allocative(bound = "")] u8);

#[allocative::root(skip)]
static ROOT: u8 = 0;
