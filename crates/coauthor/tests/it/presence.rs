//! Carets travel as presence notes (D485): small, at most one every 100 ms, and placed by
//! block identity so an edit elsewhere does not move them.

use serde_json::json;
use wordcraft_coauthor::{BlockId, MIN_PRESENCE_INTERVAL_MS, PresenceNote};

use crate::support::{T0, body, room, settle};

#[test]
fn presence_notes_stay_under_1024_bytes() {
    let far = (BlockId(u32::MAX, u32::MAX), usize::MAX);
    let note = PresenceNote { caret: far, anchor: far };
    let text = note.encode();
    assert!(text.len() < 1024, "{}", text.len());
    assert!(PresenceNote::decode(&text) == Some(note), "it reads back");
    assert!(PresenceNote::decode("").is_none());
    assert!(PresenceNote::decode("{\"caret\":[[1,2],3]}").is_none(), "both ends are needed");
    assert!(PresenceNote::decode(&format!("{text}{}", " ".repeat(1024))).is_none(), "an oversized note is not read");
}

#[test]
fn presence_is_sent_at_most_every_100_ms() {
    let (_server, mut eds) = room(&["Ana", "Ben"]);
    let ana = &mut eds[0];
    ana.caret(body(1, 0));
    assert!(ana.co.presence(&ana.s, 1_000).is_some(), "the first caret goes at once");
    assert!(ana.co.presence(&ana.s, 2_000).is_none(), "a caret that did not move says nothing");
    ana.caret(body(1, 1));
    assert!(ana.co.presence(&ana.s, 3_000).is_some());
    ana.caret(body(1, 2));
    assert!(ana.co.presence(&ana.s, 3_000 + MIN_PRESENCE_INTERVAL_MS - 1).is_none(), "too soon");
    assert!(ana.co.presence_waiting(), "and it is known to wait");
    let frame = ana.co.presence(&ana.s, 3_000 + MIN_PRESENCE_INTERVAL_MS).expect("then it goes");
    assert!(!ana.co.presence_waiting());
    assert!(frame.contains("\"presence\""), "as a presence message, not a log entry");
}

#[test]
fn remote_caret_is_placed_by_identity_after_an_insert_above() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    eds[0].caret(body(2, 3));
    let note = {
        let ana = &mut eds[0];
        let frame = ana.co.presence(&ana.s, 100).expect("the caret is sent");
        let message: serde_json::Value = serde_json::from_str(&frame).expect("a frame is JSON");
        PresenceNote::decode(message["payload"].as_str().expect("a note")).expect("the note reads")
    };
    eds[1].caret(body(0, 4));
    let enter = eds[1].submit("text.newParagraph", json!({}), 200).expect("Enter is shared");
    server.share(&mut eds, 1, &enter, T0, 210);
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    let (caret, anchor) = eds[1].co.place(&note).expect("the paragraph is still there");
    assert_eq!(caret, body(3, 3), "it moved down with its paragraph");
    assert_eq!(anchor, caret);
}

#[test]
fn a_presence_note_does_not_touch_the_session() {
    let (_server, mut eds) = room(&["Ana", "Ben"]);
    let ben = &mut eds[1];
    let before = ben.s.rev();
    let frame = json!({"type": "presence", "participant": 1, "payload": "x"});
    ben.co.receive(&frame.to_string(), 100).expect("a presence note is accepted");
    ben.co.sync_outside(&mut ben.s, 101).expect("nothing to share");
    assert_eq!(ben.s.rev(), before, "others' carets must not relay out the document ten times a second");
}
