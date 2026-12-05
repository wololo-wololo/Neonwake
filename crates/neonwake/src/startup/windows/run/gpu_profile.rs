//! Explicit capture or visible presentation composition; CPU mode never constructs a device.
use nw_exec::services::Dispatcher;
use nw_memory::Memory;

pub(super) const FLAG: &str = "--gpu-capture";
pub(super) const PRESENT_FLAG: &str = "--gpu-present";
/// Profile (format, device ordinal, qualified guest word), followed by measured
/// installed, cleanup (0 unknown, 1 clean, 2 failed), submissions, frames,
/// blanks, last bytes, last version + 1 (0 absent), private checksum, queued,
/// retired presentations and hidden completions. Format tags 1/2 capture,
/// 3/4 present; both pairs mean RGBA8/BGRA8 respectively.
pub(super) type Report = [u64; 14];

pub(super) fn parse(text: &str) -> Option<Report> {
    let mut fields = text.split(':');
    let device: u32 = fields.next()?.parse().ok()?;
    let format = match fields.next()? {
        "rgba8-srgb" => 1,
        "bgra8-srgb" => 2,
        _ => return None,
    };
    let word = fields.next()?.strip_prefix("0x")?;
    if word.is_empty() || word.len() > 16 || !word.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let word = u64::from_str_radix(word, 16).ok().filter(|w| *w != 0)?;
    if fields.next().is_some() {
        return None;
    }
    Some([
        format,
        u64::from(device),
        word,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ])
}

pub(super) fn parse_flag(flag: &str, text: &str) -> Option<Report> {
    let mut r = parse(text)?;
    match flag {
        FLAG => {}
        PRESENT_FLAG => r[0] += 2,
        _ => return None,
    }
    Some(r)
}

pub(super) fn consistent(r: &Report) -> bool {
    if r[0] == 0 {
        return *r == [0; 14];
    }
    (1..=4).contains(&r[0])
        && r[1] <= u64::from(u32::MAX)
        && r[2] != 0
        && r[3] <= 1
        && r[4] <= 2
        && r[8] <= 64 << 20
        && (r[3] != 0 || r[4..] == [0; 10])
        && (r[6] != 0 || r[8..11] == [0; 3])
        && ((r[8] == 0) == (r[9] == 0))
        && (if r[0] <= 2 {
            r[11..] == [0; 3]
        } else {
            r[6..11] == [0; 5]
        })
        && r[12].checked_add(r[13]).is_some_and(|done| done <= r[11])
}

pub(super) fn mode(r: &Report) -> &'static str {
    match r[0] {
        0 => "off",
        1 | 2 => "capture",
        _ => "present",
    }
}
pub(super) fn format(r: &Report) -> &'static str {
    match r[0] {
        1 | 3 => "rgba8-srgb",
        2 | 4 => "bgra8-srgb",
        _ => "none",
    }
}

pub(super) struct RunOutput {
    #[cfg(feature = "gpu")]
    capture: Option<nw_vulkan::provider::Capture>,
    #[cfg(feature = "gpu")]
    presentation: Option<nw_vulkan::provider::PresentationObserver>,
}
impl RunOutput {
    pub(super) fn record(&self, report: &mut Report) {
        #[cfg(not(feature = "gpu"))]
        let _ = report;
        #[cfg(feature = "gpu")]
        if let Some(capture) = &self.capture {
            let status = capture.status();
            report[4] = match status.cleanup {
                None => 0,
                Some(true) => 1,
                Some(false) => 2,
            };
            report[5] = status.submissions;
            report[6] = status.frames;
            report[7] = status.blanks;
            report[8] = status.bytes as u64;
            report[9] = status.version.map_or(0, |v| v.saturating_add(1));
            report[10] = status.checksum;
        }
        #[cfg(feature = "gpu")]
        if let Some(p) = &self.presentation {
            let status = p.status();
            report[4] = match status.cleanup {
                None => 0,
                Some(true) => 1,
                Some(false) => 2,
            };
            report[5] = status.submissions;
            report[11] = status.queued;
            report[12] = status.presented;
            report[13] = status.hidden;
        }
    }
}

pub(super) fn install(
    dispatcher: &mut Dispatcher,
    memory: &Memory,
    report: &mut Report,
) -> Result<RunOutput, &'static str> {
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (dispatcher, memory);
        if report[0] != 0 {
            return Err("gpu-feature-unavailable");
        }
        Ok(RunOutput {})
    }
    #[cfg(feature = "gpu")]
    {
        use nw_vulkan::{
            provider::{PixelFormat, Provider},
            schedule::Scheduler,
        };
        if report[0] == 0 {
            return Ok(RunOutput {
                capture: None,
                presentation: None,
            });
        }
        let format = match report[0] {
            1 | 3 => PixelFormat::Rgba8,
            2 | 4 => PixelFormat::Bgra8,
            _ => return Err("gpu-profile-invalid"),
        };
        let scheduler = Scheduler::new(memory.clone(), report[1] as usize, 8, 64 << 20)
            .map_err(|_| "gpu-device-unavailable")?;
        let mut provider = Provider::new(scheduler);
        if !provider.supports(format) {
            return Err("gpu-format-unavailable");
        }
        let output = if report[0] <= 2 {
            RunOutput {
                capture: Some(
                    provider
                        .enable_capture()
                        .map_err(|_| "gpu-capture-unavailable")?,
                ),
                presentation: None,
            }
        } else {
            let screen =
                nw_vulkan::screen::WindowScreen::new(report[1] as usize, (960, 540), false)
                    .map_err(|_| "gpu-window-unavailable")?;
            RunOutput {
                capture: None,
                presentation: Some(
                    provider
                        .enable_presentation(screen)
                        .map_err(|_| "gpu-presentation-unavailable")?,
                ),
            }
        };
        dispatcher
            .install_gpu(provider, &[(report[2], format)])
            .map_err(|_| "gpu-install-refused")?;
        report[3] = 1;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn presentation_record_rejects_cross_mode_and_impossible_completions() {
        let mut r = parse_flag(PRESENT_FLAG, "0:bgra8-srgb:0x1").unwrap();
        assert_eq!(r[0], 4);
        assert_eq!(mode(&r), "present");
        assert_eq!(format(&r), "bgra8-srgb");
        assert!(consistent(&r));
        r[11] = 1;
        assert!(!consistent(&r));
        r[3] = 1;
        assert!(consistent(&r));
        r[12] = 1;
        assert!(consistent(&r));
        r[13] = 1;
        assert!(!consistent(&r));
        r[11] = u64::MAX;
        r[12] = u64::MAX;
        assert!(!consistent(&r));
        r[13] = 0;
        assert!(consistent(&r));
        r[6] = 1;
        assert!(!consistent(&r));
        r[6] = 0;
        r[0] = 2;
        assert!(!consistent(&r));
        assert!(parse_flag("--other", "0:rgba8-srgb:0x1").is_none());
    }
    #[test]
    fn capture_profile_requires_a_device_encoding_and_nonzero_qualified_word() {
        for bad in [
            "0",
            "auto:rgba8-srgb:0x1",
            "0:rgba8:0x1",
            "0:rgba8-srgb:0x0",
            "0:rgba8-srgb:1",
            "0:rgba8-srgb:0x12345678901234567",
            "0:rgba8-srgb:0x1:extra",
        ] {
            assert!(parse(bad).is_none(), "{bad}");
        }
        for good in ["0:rgba8-srgb:0xa0a0000000000001", "1:bgra8-srgb:0x2"] {
            assert!(consistent(&parse(good).unwrap()));
        }
        let mut r = parse("0:rgba8-srgb:0x1").unwrap();
        r[6] = 1;
        assert!(!consistent(&r));
        r[3] = 1;
        assert!(consistent(&r));
        r[8] = (64 << 20) + 1;
        assert!(!consistent(&r));
    }
}
