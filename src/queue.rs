//! Queue advance logic: shuffle + repeat, pure and unit-tested.
//! The UI supplies a random u64 (time-based); everything here is
//! deterministic given that value.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RepeatMode {
    #[default]
    Off,
    /// Wrap to the first song after the last.
    All,
    /// Replay the same song (auto-advance only; pressing Next
    /// still moves on).
    One,
}

impl RepeatMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            RepeatMode::Off => "off",
            RepeatMode::All => "all",
            RepeatMode::One => "one",
        }
    }

    pub fn from_str(s: &str) -> Option<RepeatMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(RepeatMode::Off),
            "all" => Some(RepeatMode::All),
            "one" => Some(RepeatMode::One),
            _ => None,
        }
    }

    /// Button label suffix: "Repeat: Off" / "Repeat: All" / ...
    pub fn label(&self) -> &'static str {
        match self {
            RepeatMode::Off => "Off",
            RepeatMode::All => "All",
            RepeatMode::One => "One",
        }
    }

    pub fn cycle(&self) -> RepeatMode {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        }
    }
}

/// Random index in [0, len) that is not `current` (unless the
/// queue has a single song, where current is the only choice).
fn shuffled_index(len: usize, current: usize, rand: u64) -> usize {
    if len <= 1 {
        return 0;
    }
    let pick = (rand % (len as u64 - 1)) as usize;
    if pick >= current {
        pick + 1
    } else {
        pick
    }
}

/// Where playback goes when the current song ends by itself.
/// None = queue finished.
pub fn auto_next(
    len: usize,
    current: usize,
    shuffle: bool,
    repeat: RepeatMode,
    rand: u64,
) -> Option<usize> {
    if len == 0 || current >= len {
        return None;
    }
    if repeat == RepeatMode::One {
        return Some(current);
    }
    if shuffle {
        // Shuffle keeps going until the user stops it; with
        // repeat off it still ends after... no: a shuffled queue
        // has no natural end, so shuffle alone also continues
        // (like most players). Repeat off only ends a sequential
        // queue at its last song.
        return Some(shuffled_index(len, current, rand));
    }
    if current + 1 < len {
        Some(current + 1)
    } else if repeat == RepeatMode::All {
        Some(0)
    } else {
        None
    }
}

/// Where the Next button / media key goes. Repeat One does not
/// trap manual Next. None = nothing after this (queue finished).
pub fn manual_next(
    len: usize,
    current: usize,
    shuffle: bool,
    repeat: RepeatMode,
    rand: u64,
) -> Option<usize> {
    if len == 0 || current >= len {
        return None;
    }
    if shuffle {
        return Some(shuffled_index(len, current, rand));
    }
    if current + 1 < len {
        Some(current + 1)
    } else if repeat == RepeatMode::All {
        Some(0)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_mode_config_and_cycle() {
        for m in [RepeatMode::Off, RepeatMode::All, RepeatMode::One] {
            assert_eq!(RepeatMode::from_str(m.as_str()), Some(m));
        }
        assert_eq!(RepeatMode::from_str("aneh"), None);
        assert_eq!(RepeatMode::default(), RepeatMode::Off);
        assert_eq!(RepeatMode::Off.cycle(), RepeatMode::All);
        assert_eq!(RepeatMode::All.cycle(), RepeatMode::One);
        assert_eq!(RepeatMode::One.cycle(), RepeatMode::Off);
    }

    #[test]
    fn sequential_auto_next_and_repeat_all_wrap() {
        assert_eq!(auto_next(3, 0, false, RepeatMode::Off, 0), Some(1));
        assert_eq!(auto_next(3, 2, false, RepeatMode::Off, 0), None);
        assert_eq!(auto_next(3, 2, false, RepeatMode::All, 0), Some(0));
        assert_eq!(auto_next(0, 0, false, RepeatMode::All, 0), None);
        assert_eq!(auto_next(3, 5, false, RepeatMode::All, 0), None);
    }

    #[test]
    fn repeat_one_replays_but_manual_next_moves_on() {
        assert_eq!(auto_next(3, 1, false, RepeatMode::One, 7), Some(1));
        assert_eq!(auto_next(3, 1, true, RepeatMode::One, 7), Some(1));
        assert_eq!(manual_next(3, 1, false, RepeatMode::One, 7), Some(2));
        // Manual next at the end: only Repeat All wraps.
        assert_eq!(manual_next(3, 2, false, RepeatMode::One, 7), None);
        assert_eq!(manual_next(3, 2, false, RepeatMode::All, 7), Some(0));
        assert_eq!(manual_next(3, 2, false, RepeatMode::Off, 7), None);
    }

    #[test]
    fn shuffle_never_repeats_current_except_single_song() {
        for len in 2..12usize {
            for current in 0..len {
                for rand in 0..200u64 {
                    let next = auto_next(len, current, true, RepeatMode::Off, rand).unwrap();
                    assert!(next < len);
                    assert_ne!(next, current, "len={len} current={current} rand={rand}");
                    let next = manual_next(len, current, true, RepeatMode::Off, rand).unwrap();
                    assert_ne!(next, current);
                }
            }
        }
        assert_eq!(auto_next(1, 0, true, RepeatMode::Off, 42), Some(0));
        assert_eq!(manual_next(1, 0, true, RepeatMode::Off, 42), Some(0));
    }

    #[test]
    fn shuffle_reaches_every_other_song() {
        // With len=4, current=1, rand 0..3 must cover {0,2,3}.
        let mut seen = std::collections::HashSet::new();
        for rand in 0..3u64 {
            seen.insert(shuffled_index(4, 1, rand));
        }
        assert_eq!(seen, [0, 2, 3].into_iter().collect());
    }
}
