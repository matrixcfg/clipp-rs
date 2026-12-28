// A retry belongs to the replacement decoder, which may outlive the editor.
#[derive(Default)]
pub(crate) enum Retry {
    #[default]
    Idle,
    Opening(u64),
    WaitingForTrack,
}

#[cfg_attr(test, derive(Debug, PartialEq))]
pub(super) enum Action<T> {
    Hold,
    Pause,
    Seek(f64),
    RestoreMute,
    Select(T),
}

impl Retry {
    pub(super) fn close_editor(&mut self, cursor: u64) {
        *self = match self {
            Self::Opening(_) => Self::Opening(cursor),
            _ => Self::Idle,
        };
    }

    pub(super) fn tick<T, E>(
        &mut self,
        ready: bool,
        cursor: Option<u64>,
        track: Option<T>,
        mut apply: impl FnMut(Action<T>) -> Result<(), E>,
    ) -> Result<(), E> {
        if let Self::Opening(saved) = *self {
            // GStreamer can report playing before delivering the first frame.
            apply(Action::Hold)?;
            if !ready {
                return Ok(());
            }
            apply(Action::Pause)?;
            apply(Action::Seek(cursor.unwrap_or(saved) as f64 / 1e6))?;
            if track.is_none() {
                // The editor closed or its metadata probe is still running.
                apply(Action::RestoreMute)?;
            }
            *self = if cursor.is_some() {
                Self::WaitingForTrack
            } else {
                Self::Idle
            };
        }
        if let Self::WaitingForTrack = self
            && let Some(index) = track
        {
            apply(Action::Select(index))?;
            *self = Self::Idle;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Action::*, *};

    fn tick(
        retry: &mut Retry,
        ready: bool,
        cursor: Option<u64>,
        track: Option<i32>,
    ) -> Vec<Action<i32>> {
        let mut actions = Vec::new();
        retry
            .tick(ready, cursor, track, |action| {
                actions.push(action);
                Ok::<_, ()>(())
            })
            .unwrap();
        actions
    }

    #[test]
    fn delayed_first_frame_holds_the_marker_and_restores_the_latest_edit_once() {
        let mut retry = Retry::Opening(3_000_000);
        for _ in 0..3 {
            assert_eq!(tick(&mut retry, false, Some(3_000_000), Some(1)), [Hold]);
        }
        assert_eq!(
            tick(&mut retry, true, Some(4_000_000), Some(2)),
            [Hold, Pause, Seek(4.), Select(2)]
        );
        assert!(tick(&mut retry, true, Some(4_000_000), Some(2)).is_empty());
    }

    #[test]
    fn late_metadata_applies_the_track_without_seeking_again() {
        let mut retry = Retry::Opening(3_000_000);
        assert_eq!(
            tick(&mut retry, true, Some(3_000_000), None),
            [Hold, Pause, Seek(3.), RestoreMute]
        );
        assert!(tick(&mut retry, true, Some(3_000_000), None).is_empty());
        assert_eq!(
            tick(&mut retry, true, Some(3_000_000), Some(1)),
            [Select(1)]
        );
        assert!(tick(&mut retry, true, Some(3_000_000), Some(1)).is_empty());
    }

    #[test]
    fn closing_during_retry_keeps_the_pause_before_restoring_sound() {
        let mut retry = Retry::Opening(3_000_000);
        retry.close_editor(4_000_000);
        assert_eq!(tick(&mut retry, false, None, None), [Hold]);
        assert_eq!(
            tick(&mut retry, true, None, None),
            [Hold, Pause, Seek(4.), RestoreMute]
        );
        assert!(tick(&mut retry, true, None, None).is_empty());
    }

    #[test]
    fn failed_restore_never_enables_sound() {
        for failure in [Pause, Seek(3.)] {
            let mut retry = Retry::Opening(3_000_000);
            let result = retry.tick(true, Some(3_000_000), Some(1), |action| {
                assert!(!matches!(action, Select(_) | RestoreMute));
                if action == failure {
                    Err("failed")
                } else {
                    Ok(())
                }
            });
            assert_eq!(result, Err("failed"));
        }
    }
}
