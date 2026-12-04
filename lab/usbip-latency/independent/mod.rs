#[cfg(windows)]
mod process_loopback;
#[cfg(any(windows, test))]
mod report;
mod signal;
#[cfg(windows)]
mod windows_audio;

#[cfg(windows)]
pub(super) use windows_audio::run;

pub(super) fn queue_target(capacity: u32, requested: u32, matched: bool) -> Result<u32, String> {
    if capacity == 0 || requested == 0 {
        return Err("render capacity and queue target must be positive".into());
    }
    if matched && requested > capacity {
        return Err(format!(
            "profile unavailable: requested queue {requested} exceeds capacity {capacity}"
        ));
    }
    Ok(requested.min(capacity))
}

fn render_budget(capacity: u32, target: u32, padding: u32) -> Result<u32, String> {
    if padding > capacity || target > capacity {
        return Err(format!(
            "invalid queue state: capacity={capacity} target={target} padding={padding}"
        ));
    }
    Ok(target.saturating_sub(padding))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_queue_handles_the_280_frame_eventmin_regression() {
        let target = queue_target(280, 480, false).unwrap();
        assert_eq!(target, 280);
        for (padding, expected) in [(0, 280), (40, 240), (279, 1), (280, 0)] {
            assert_eq!(render_budget(280, target, padding).unwrap(), expected);
        }
        assert!(queue_target(280, 480, true).is_err());
        assert_eq!(queue_target(960, 480, true).unwrap(), 480);
        assert_eq!(render_budget(960, 480, 500).unwrap(), 0);
        assert!(render_budget(280, target, 281).is_err());
        assert!(queue_target(0, 1, false).is_err());
    }
}
