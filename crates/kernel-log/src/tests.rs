extern crate std;
use super::*;
use std::{format, thread};

fn entry(n: usize) -> Record {
    Record::new(Level::Info, "test", format_args!("{n}"))
}

#[test]
fn readers_replay_and_lag_independently() {
    let log = History::<2>::new();
    let mut slow = Cursor::default();
    log.append(entry(0));
    let mut live = log.tail();
    for n in 1..5 {
        log.append(entry(n));
        let r = log.read(&mut live).unwrap().unwrap();
        assert_eq!(r.sequence, n as u64);
        assert_eq!(r.message.as_str(), format!("{n}"));
    }
    assert_eq!(log.read(&mut slow).unwrap_err(), Lost(3));
    for seq in [3, 4] {
        assert_eq!(log.read(&mut slow).unwrap().unwrap().sequence, seq);
    }
    assert!(log.read(&mut live).unwrap().is_none());
}

#[test]
fn overflow_preserves_utf8_and_marks_truncation() {
    let input = format!("{}🦀", "x".repeat(1023));
    let r = Record::new(Level::Warn, "warn", format_args!("{input}"));
    assert_eq!(r.message.len(), 1023);
    assert!(format!("{r}").ends_with(" [truncated]\n"));
    let exact = "λ".repeat(512);
    assert!(!Record::new(Level::Info, "ok", format_args!("{exact}")).truncated);
}

#[test]
fn concurrent_producers_publish_whole_records() {
    let log = History::<8>::new();
    thread::scope(|scope| {
        for id in 0..4 {
            let log = &log;
            scope.spawn(move || {
                for _ in 0..100 {
                    log.append(entry(id));
                }
            });
        }
    });
    let mut c = Cursor::default();
    assert_eq!(log.read(&mut c).unwrap_err(), Lost(392));
    for seq in 392..400 {
        let r = log.read(&mut c).unwrap().unwrap();
        assert_eq!(r.sequence, seq);
        assert!(r.message.parse::<usize>().unwrap() < 4);
    }
}

#[test]
fn firmware_and_managed_output_have_independent_history() {
    let log = History::<3>::new();
    log.append(entry(0));
    let mut firmware = std::string::String::new();
    log.replay(&mut firmware).unwrap();
    log.append(entry(1)); // gap after ExitBootServices
    let mut serial = std::string::String::new();
    log.replay(&mut serial).unwrap();
    assert_eq!(firmware, "0");
    assert_eq!(serial, "01");
}

#[test]
fn replay_releases_the_ring_before_calling_a_reentrant_sink() {
    struct Sink<'a>(&'a History<2>);
    impl Write for Sink<'_> {
        fn write_str(&mut self, _: &str) -> fmt::Result {
            self.0.append(entry(1));
            Err(fmt::Error)
        }
    }
    let log = History::new();
    log.append(entry(0));
    assert!(log.replay(&mut Sink(&log)).is_err());
    let mut output = std::string::String::new();
    log.replay(&mut output).unwrap();
    assert_eq!(output, "01");
}

#[test]
fn firmware_and_streaming_output_agree_on_gaps_and_truncation() {
    let log = History::<2>::new();
    log.append(entry(0));
    log.append(Record::new(Level::Info, "guest", format_args!("fragment")));
    let text = "x".repeat(1023);
    log.append(Record::new(Level::Warn, "test", format_args!("{text}🦀")));

    let end = log.tail();
    let mut firmware = std::string::String::new();
    log.replay(&mut firmware).unwrap();
    let mut stream = std::string::String::new();
    let mut cursor = Cursor::default();
    while let Some(record) = log.read_for_output(&mut cursor) {
        stream.extend(record.parts());
    }
    assert_eq!(
        firmware,
        format!("log: lost 1 records\nfragment{text} [truncated]\n")
    );
    assert_eq!(stream, firmware);
    assert_eq!(cursor, end);
    assert_eq!(log.tail(), end);
}
