use super::*;

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Print(char),
    Execute(u8),
    Csi(Params, bool, u8),
    Osc(Vec<Vec<u8>>, bool),
    Hook(Params, bool, u8),
    Put(u8),
    Unhook,
    Escape(u8),
}

#[derive(Default)]
struct Events(Vec<Event>);

impl Perform for Events {
    fn print(&mut self, c: char) {
        self.0.push(Event::Print(c));
    }

    fn execute(&mut self, byte: u8) {
        self.0.push(Event::Execute(byte));
    }

    fn csi_dispatch(&mut self, params: &Params, _: &[u8], ignore: bool, action: u8) {
        self.0.push(Event::Csi(params.clone(), ignore, action));
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        self.0.push(Event::Osc(
            params.iter().map(|param| param.to_vec()).collect(),
            bell_terminated,
        ));
    }

    fn hook(&mut self, params: &Params, _: &[u8], ignore: bool, action: u8) {
        self.0.push(Event::Hook(params.clone(), ignore, action));
    }

    fn put(&mut self, byte: u8) {
        self.0.push(Event::Put(byte));
    }

    fn unhook(&mut self) {
        self.0.push(Event::Unhook);
    }

    fn esc_dispatch(&mut self, _: &[u8], _: bool, byte: u8) {
        self.0.push(Event::Escape(byte));
    }
}

fn feed<C: CharAccumulator>(parser: &mut Parser<C>, events: &mut Events, bytes: &[u8]) {
    for &byte in bytes {
        parser.advance(events, byte);
    }
}

fn one_param(value: u16) -> Params {
    let mut params = Params::default();
    params.push(value);
    params
}

#[test]
fn typed_constructor_and_immediate_completion() {
    #[derive(Default)]
    struct Immediate;

    impl CharAccumulator for Immediate {
        fn add(&mut self, byte: u8) -> Option<char> {
            Some(char::from(byte))
        }
    }

    let mut parser: Parser<Immediate> = Parser::<Immediate>::new();
    let mut events = Events::default();
    feed(
        &mut parser,
        &mut events,
        b"\xc2A\xc2\x1b[31m\xc2\x18\xc2\x1aB",
    );
    assert_eq!(
        events.0,
        [
            Event::Print('Â'),
            Event::Print('A'),
            Event::Print('Â'),
            Event::Csi(one_param(31), false, b'm'),
            Event::Print('Â'),
            Event::Execute(0x18),
            Event::Print('Â'),
            Event::Execute(0x1a),
            Event::Print('B'),
        ]
    );
}

#[test]
fn transition_callbacks_keep_exit_action_before_following_controls() {
    let mut parser: Parser = Parser::new();
    let mut events = Events::default();
    feed(
        &mut parser,
        &mut events,
        b"\x1bP1qAB\x18\x1b]0;title\x1b\\Z",
    );
    assert_eq!(
        events.0,
        [
            Event::Hook(one_param(1), false, b'q'),
            Event::Put(b'A'),
            Event::Put(b'B'),
            Event::Unhook,
            Event::Execute(0x18),
            Event::Osc(vec![b"0".to_vec(), b"title".to_vec()], false),
            Event::Escape(b'\\'),
            Event::Print('Z'),
        ]
    );
}

#[test]
fn dcs_reports_parameter_overflow() {
    let mut parser: Parser = Parser::new();
    for count in [params::MAX_PARAMS, params::MAX_PARAMS + 1] {
        let body = "1;".repeat(count - 1) + "1";
        let input = format!("\x1bP{body}qX\x1b\\");
        let mut events = Events::default();
        feed(&mut parser, &mut events, input.as_bytes());

        let [Event::Hook(params, ignore, b'q'), Event::Put(b'X'), Event::Unhook, Event::Escape(b'\\')] =
            events.0.as_slice()
        else {
            panic!("unexpected callbacks: {:?}", events.0);
        };
        assert_eq!(params.len(), params::MAX_PARAMS);
        assert_eq!(*ignore, count > params::MAX_PARAMS);
    }
}

#[test]
fn iterator_bounds_count_groups_not_slots() {
    fn assert_bounds(params: &Params, expected: &[&[u16]]) {
        assert_eq!(params.len(), expected.iter().map(|group| group.len()).sum());
        let mut iter = params.iter();
        for (i, &group) in expected.iter().enumerate() {
            let remaining = expected.len() - i;
            let (lower, upper) = iter.size_hint();
            assert!(lower <= remaining && remaining <= upper.unwrap());
            assert_eq!(iter.next(), Some(group));
        }
        assert_eq!(iter.size_hint(), (0, Some(0)));
        assert_eq!(iter.next(), None);
    }

    assert_bounds(&Params::default(), &[]);
    let list = [1; params::MAX_PARAMS];
    let full_group = "1:".repeat(params::MAX_PARAMS - 1) + "1";
    let full_list = "1;".repeat(params::MAX_PARAMS - 1) + "1";
    let ordinary = [&[1][..], &[2][..]];
    let colon = [&[1, 2, 3][..]];
    let mixed = [&[1, 2][..], &[3][..], &[4, 5][..]];
    let full_list_groups = [&[1][..]; params::MAX_PARAMS];
    let full_colon_group = [&list[..]];
    let mut parser = Parser::<DefaultCharAccumulator>::new();
    for (input, expected) in [
        ("1;2", &ordinary[..]),
        ("1:2:3", &colon[..]),
        ("1:2;3;4:5", &mixed[..]),
        (&full_list, &full_list_groups[..]),
        (&full_group, &full_colon_group[..]),
    ] {
        let mut events = Events::default();
        feed(
            &mut parser,
            &mut events,
            format!("\x1b[{input}m").as_bytes(),
        );
        let [Event::Csi(params, false, b'm')] = events.0.as_slice() else {
            panic!("unexpected callback: {:?}", events.0);
        };
        assert_bounds(params, expected);
    }
}

#[test]
fn param_equality_ignores_inactive_slots_and_non_headers() {
    fn snapshot(input: &[u8]) -> Params {
        let mut parser = Parser::<DefaultCharAccumulator>::new();
        let mut events = Events::default();
        feed(&mut parser, &mut events, input);
        match events.0.pop() {
            Some(Event::Csi(params, false, b'm')) => params,
            event => panic!("unexpected callback: {event:?}"),
        }
    }

    assert_eq!(snapshot(b"\x1b[3m"), snapshot(b"\x1b[1;2m\x1b[3m"));
    assert_eq!(snapshot(b"\x1b[3:4m"), snapshot(b"\x1b[1;2m\x1b[3:4m"));
    assert_ne!(snapshot(b"\x1b[3:4m"), snapshot(b"\x1b[3;4m"));
    assert_ne!(snapshot(b"\x1b[3:4m"), snapshot(b"\x1b[3:5m"));
}

#[test]
fn osc_raw_limit_preserves_separators_but_drops_overflow() {
    let mut parser = Parser::<DefaultCharAccumulator>::new();
    for raw_len in [MAX_OSC_RAW - 1, MAX_OSC_RAW, MAX_OSC_RAW + 1] {
        let mut events = Events::default();
        let payload = vec![b'a'; raw_len - 1];
        feed(&mut parser, &mut events, b"\x1b]0;");
        feed(&mut parser, &mut events, &payload);
        feed(&mut parser, &mut events, b";;\x07");
        if raw_len <= MAX_OSC_RAW {
            assert_eq!(
                events.0,
                [Event::Osc(vec![vec![b'0'], payload, vec![], vec![]], true)]
            );
        } else {
            assert!(events.0.is_empty());
        }
        assert!(parser.osc_raw.is_empty());
        assert!(parser.clone().osc_raw.is_empty());
    }

    let mut events = Events::default();
    feed(&mut parser, &mut events, b"\x1b]0;");
    feed(&mut parser, &mut events, &vec![b'a'; MAX_OSC_RAW - 2]);
    feed(&mut parser, &mut events, "é".as_bytes());
    feed(&mut parser, &mut events, b"\x07\x1b]0;z\x07");
    assert_eq!(
        events.0,
        [Event::Osc(vec![b"0".to_vec(), b"z".to_vec()], true)]
    );
}

#[test]
fn osc_field_limit_counts_empty_fields_and_stops_buffering() {
    let mut parser = Parser::<DefaultCharAccumulator>::new();
    let mut events = Events::default();
    feed(&mut parser, &mut events, b"\x1b]");
    feed(&mut parser, &mut events, &[b';'; MAX_OSC_PARAMS - 1]);
    feed(&mut parser, &mut events, b"\x07");
    assert_eq!(events.0, [Event::Osc(vec![vec![]; MAX_OSC_PARAMS], true)]);
    events.0.clear();

    feed(&mut parser, &mut events, b"\x1b]0");
    feed(&mut parser, &mut events, &[b';'; MAX_OSC_PARAMS]);
    for _ in 0..MAX_OSC_RAW + 1 {
        parser.advance(&mut events, b'x');
    }
    assert!(parser.osc_raw.is_empty());
    assert!(events.0.is_empty());
    assert_eq!(parser.state, State::OscString);

    feed(&mut parser, &mut events, b"\x07\x1b]recovered\x07");
    assert_eq!(events.0, [Event::Osc(vec![b"recovered".to_vec()], true)]);
}

#[cfg(not(feature = "core"))]
#[test]
fn unclosed_osc_stays_bounded_and_keeps_only_small_reusable_capacity() {
    let mut parser = Parser::<DefaultCharAccumulator>::new();
    let mut events = Events::default();
    feed(&mut parser, &mut events, b"\x1b]");
    for _ in 0..MAX_OSC_RAW {
        parser.advance(&mut events, b'x');
    }
    assert_eq!(parser.osc_raw.len(), MAX_OSC_RAW);
    assert!(parser.osc_raw.capacity() <= MAX_OSC_RAW);
    assert!(events.0.is_empty());

    parser.advance(&mut events, b'x');
    assert!(parser.osc_raw.is_empty());
    assert_eq!(parser.osc_raw.capacity(), 0);
    assert!(parser.clone().osc_raw.is_empty());

    feed(&mut parser, &mut events, b"\x07\x1b]small\x07");
    assert_eq!(events.0, [Event::Osc(vec![b"small".to_vec()], true)]);
    let small_capacity = parser.osc_raw.capacity();
    assert!(small_capacity >= b"small".len());
    assert!(small_capacity <= MAX_RETAINED_OSC_CAPACITY);
    feed(&mut parser, &mut events, b"\x1b]again\x07");
    assert_eq!(parser.osc_raw.capacity(), small_capacity);

    feed(&mut parser, &mut events, b"\x1b]");
    feed(
        &mut parser,
        &mut events,
        &vec![b'a'; MAX_RETAINED_OSC_CAPACITY + 1],
    );
    parser.advance(&mut events, 0x07);
    assert_eq!(parser.osc_raw.capacity(), 0);
    assert!(matches!(events.0.last(), Some(Event::Osc(fields, true))
        if fields[0].len() == MAX_RETAINED_OSC_CAPACITY + 1));
}

#[cfg(feature = "utf8")]
#[test]
fn malformed_utf8_retries_ascii_controls_and_new_leads() {
    let mut parser = Parser::<DefaultCharAccumulator>::new();
    let mut events = Events::default();
    feed(
        &mut parser,
        &mut events,
        b"\xc2A\xe2\x82\x1b[31m\xc2\x18\xc2\x1a\xc2\xc3\xa9\xf0\x9f\x92!",
    );
    assert_eq!(
        events.0,
        [
            Event::Print('\u{fffd}'),
            Event::Print('A'),
            Event::Print('\u{fffd}'),
            Event::Csi(one_param(31), false, b'm'),
            Event::Print('\u{fffd}'),
            Event::Execute(0x18),
            Event::Print('\u{fffd}'),
            Event::Execute(0x1a),
            Event::Print('\u{fffd}'),
            Event::Print('é'),
            Event::Print('\u{fffd}'),
            Event::Print('!'),
        ]
    );
}

#[cfg(feature = "utf8")]
#[test]
fn valid_utf8_continuations_are_not_interpreted_as_controls() {
    let mut parser = Parser::<DefaultCharAccumulator>::new();
    let mut events = Events::default();
    for ch in ['Ü', '中', '🦀'] {
        events.0.clear();
        let mut buf = [0; 4];
        let bytes = ch.encode_utf8(&mut buf).as_bytes();
        let (last, prefix) = bytes.split_last().unwrap();
        feed(&mut parser, &mut events, prefix);
        assert!(events.0.is_empty());
        parser.advance(&mut events, *last);
        assert_eq!(events.0, [Event::Print(ch)]);
    }

    events.0.clear();
    // This disallowed continuation could otherwise be read as a C1 control.
    feed(&mut parser, &mut events, b"\xe0\x9c!");
    assert_eq!(events.0, [Event::Print('\u{fffd}'), Event::Print('!')]);
}
