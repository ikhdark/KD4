fn _root_register_root() {}

#[derive(allocative::Allocative)]
struct RootValue(u32);

#[allocative::root]
static ROOT: RootValue = RootValue(1);
#[allow(non_upper_case_globals)]
#[allocative::root]
static Root: RootValue = RootValue(2);
#[allow(non_upper_case_globals)]
#[allocative::root]
static r#type: RootValue = RootValue(3);
#[allow(non_upper_case_globals)]
#[allocative::root]
static r#plain: RootValue = RootValue(4);
#[allow(non_upper_case_globals)]
#[allocative::root]
static register_allocative_root: RootValue = RootValue(5);

#[cfg(any())]
#[allocative::root]
static REMOVED: Missing = Missing;
#[allocative::root]
#[cfg(any())]
static REMOVED_AFTER_ATTRIBUTE: Missing = Missing;

#[test]
fn all_roots_are_registered_once() {
    #[allocative::root]
    static BLOCK_ROOT: RootValue = RootValue(6);

    let mut graph = allocative::FlameGraphBuilder::default();
    graph.visit_global_roots();
    assert_eq!(
        graph.finish_and_write_flame_graph(),
        "allocative_native_fixture::RootValue;0;u32 24\n"
    );
}
