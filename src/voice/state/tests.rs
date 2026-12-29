use super::*;

fn sample_song(title: &str) -> Song {
    Song {
        url: format!("https://www.youtube.com/watch?v={}", title),
        title: title.to_string(),
        artist: None,
        thumbnail: None,
        duration: 100.0,
        status: SongStatus::Ready,
        requester_id: None,
        requester_name: None,
        requester_avatar: None,
        requester_handle: None,
        queue_id: Some(format!("qid-{}", title)),
        error: None,
        stream_url: None,
        stream_user_agent: None,
    }
}

#[test]
fn strict_fifo_waits_for_pending_track_and_skips_failed_tracks() {
    let mut state = GuildMusicState::new(1, 0.75);
    state.transition_to(PlaybackStatus::Idle, "joined");

    let mut slow = sample_song("slow1");
    slow.status = SongStatus::Loading;
    let fast = sample_song("fast2");
    state.queue.push(slow);
    state.queue.push(fast);

    assert!(state.advance_next_track().is_none());
    assert_eq!(state.status, PlaybackStatus::Idle);
    assert_eq!(state.queue_index, -1);

    assert!(state.apply_ingested_song("qid-slow1", Err("unavailable".to_string())));
    let next = state.advance_next_track().expect("should advance to fast2");
    assert_eq!(next.title, "fast2");
    assert_eq!(state.queue_index, 1);
}

#[test]
fn all_error_queue_with_loop_enabled_terminates_without_infinite_loop() {
    let mut state = GuildMusicState::new(1, 0.75);
    state.loop_enabled = true;
    let mut broken1 = sample_song("b1");
    broken1.status = SongStatus::Error;
    let mut broken2 = sample_song("b2");
    broken2.status = SongStatus::Error;
    state.queue.push(broken1);
    state.queue.push(broken2);

    assert!(state.advance_next_track().is_none());
    assert_eq!(state.status, PlaybackStatus::Idle);
    assert!(state.current_song.is_none());
}

#[test]
fn remove_queue_item_by_id_keeps_queue_index_consistent() {
    let mut state = GuildMusicState::new(1, 0.75);
    state.transition_to(PlaybackStatus::Playing, "playing");
    state.queue.push(sample_song("s1"));
    state.queue.push(sample_song("s2"));
    state.queue.push(sample_song("s3"));
    state.queue_index = 2;

    let removed = state.remove_queue_item_by_id("qid-s1");
    assert_eq!(removed.as_deref(), Some("qid-s1"));
    assert_eq!(state.queue_index, 1);
    assert_eq!(state.queue[1].title, "s3");
}

#[test]
fn clear_preserving_active_returns_removed_queue_ids() {
    let mut state = GuildMusicState::new(1, 0.75);
    state.transition_to(PlaybackStatus::Playing, "playing");
    state.queue.push(sample_song("s1"));
    state.queue.push(sample_song("s2"));
    state.queue.push(sample_song("s3"));
    state.queue_index = 0;

    let removed = state.clear_queue_preserving_active();
    assert_eq!(removed, vec!["qid-s2".to_string(), "qid-s3".to_string()]);
    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.queue[0].title, "s1");
}

#[test]
fn adding_second_song_after_first_finishes_plays_second_song_not_first() {
    let mut state = GuildMusicState::new(1, 0.75);
    state.transition_to(PlaybackStatus::Idle, "joined");

    state.queue.push(sample_song("XUrmskUYoas"));
    assert!(state.should_auto_start_on_enqueue());
    let first = state.advance_next_track().expect("should select song 1");
    assert_eq!(first.title, "XUrmskUYoas");
    assert_eq!(state.queue_index, 0);
    assert_eq!(state.status, PlaybackStatus::Loading);

    state.transition_to(PlaybackStatus::Playing, "started");
    let after_first = state.advance_next_track();
    assert!(after_first.is_none());
    assert_eq!(state.status, PlaybackStatus::Idle);
    assert!(state.current_song.is_none());
    assert_eq!(state.queue_index, 0);

    state.queue.push(sample_song("WWEs82u37Mw"));
    assert!(state.should_auto_start_on_enqueue());
    let second = state.advance_next_track().expect("should select song 2");
    assert_eq!(second.title, "WWEs82u37Mw");
    assert_eq!(state.queue_index, 1);
    assert_eq!(state.status, PlaybackStatus::Loading);
}

#[test]
fn enqueue_while_loading_or_paused_does_not_interrupt_current_track() {
    let mut state = GuildMusicState::new(1, 0.75);
    state.transition_to(PlaybackStatus::Loading, "buffering song 1");
    assert!(!state.should_auto_start_on_enqueue());

    state.transition_to(PlaybackStatus::Paused, "paused song 1");
    assert!(!state.should_auto_start_on_enqueue());
}

#[test]
fn clear_and_remove_keep_queue_index_consistent_when_idle() {
    let mut state = GuildMusicState::new(1, 0.75);
    state.queue.push(sample_song("song1"));
    state.advance_next_track();
    state.transition_to(PlaybackStatus::Playing, "playing");
    state.advance_next_track();

    state.remove_queue_item(1);
    assert!(state.queue.is_empty());
    assert_eq!(state.queue_index, -1);

    state.queue.push(sample_song("song1"));
    state.advance_next_track();
    state.transition_to(PlaybackStatus::Playing, "playing");
    state.advance_next_track();
    state.clear_queue_preserving_active();
    assert!(state.queue.is_empty());
    assert_eq!(state.queue_index, -1);
}

#[test]
fn mark_current_track_failed_records_error_and_marks_queue_entry() {
    let mut state = GuildMusicState::new(1, 0.75);
    state.queue.push(sample_song("broken_vid"));
    state.advance_next_track();
    state.mark_current_track_failed("broken_vid", "Unavailable (HTTP 403)");

    assert_eq!(state.status, PlaybackStatus::Idle);
    assert!(state.current_song.is_none());
    assert_eq!(
        state.queue[0].error.as_deref(),
        Some("Unavailable (HTTP 403)")
    );
    assert!(state
        .playback_error
        .as_deref()
        .unwrap()
        .contains("broken_vid"));

    state.clear_track_error();
    assert!(state.playback_error.is_none());
    assert!(state.queue[0].error.is_none());
}
