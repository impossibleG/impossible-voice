//! Timed transcript shapes: OpenAI-style `verbose_json`, `SubRip` (SRT), and `WebVTT`.

use std::fmt::Write as _;

use impossible_voice_stt::{TimedTranscript, Word};
use serde::Serialize;

/// A segment closes when the next word starts after at least this much silence.
const SEGMENT_PAUSE_SECONDS: f32 = 0.6;
/// Longest segment, so subtitle cues stay readable.
const MAX_SEGMENT_SECONDS: f32 = 6.0;
/// Longest segment text: two subtitle lines of 42 characters.
const MAX_SEGMENT_CHARS: usize = 84;

/// One timed span of the transcript.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Segment {
    pub(crate) id: usize,
    pub(crate) start: f64,
    pub(crate) end: f64,
    pub(crate) text: String,
}

/// One timed word in the `verbose_json` word shape.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct TimedWord {
    pub(crate) word: String,
    pub(crate) start: f64,
    pub(crate) end: f64,
}

/// OpenAI-compatible `verbose_json` transcription body.
#[derive(Debug, Serialize)]
pub(crate) struct VerboseTranscription {
    task: &'static str,
    language: &'static str,
    duration: f64,
    text: String,
    segments: Vec<Segment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    words: Option<Vec<TimedWord>>,
}

impl VerboseTranscription {
    pub(crate) fn new(transcript: TimedTranscript, include_words: bool) -> Self {
        let segments = segments(&transcript);
        let words = include_words.then(|| {
            transcript
                .words
                .iter()
                .map(|word| TimedWord {
                    word: word.text.clone(),
                    start: seconds(word.start_seconds),
                    end: seconds(word.end_seconds),
                })
                .collect()
        });
        Self {
            task: "transcribe",
            language: "english",
            duration: seconds(transcript.duration_seconds),
            text: transcript.text,
            segments,
            words,
        }
    }
}

/// Groups words into readable segments.
///
/// A new segment starts after a pause, or when the current one would grow past
/// [`MAX_SEGMENT_SECONDS`] or [`MAX_SEGMENT_CHARS`]. Without word timings, non-empty text is one
/// segment spanning the recording.
pub(crate) fn segments(transcript: &TimedTranscript) -> Vec<Segment> {
    if transcript.words.is_empty() {
        let text = transcript.text.trim();
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![Segment {
                id: 0,
                start: 0.0,
                end: seconds(transcript.duration_seconds),
                text: text.to_owned(),
            }]
        };
    }
    let mut groups: Vec<Vec<&Word>> = Vec::new();
    for word in &transcript.words {
        let split = groups.last().is_none_or(|group| {
            let (Some(first), Some(last)) = (group.first(), group.last()) else {
                return true;
            };
            let chars = group.iter().map(|word| word.text.len() + 1).sum::<usize>();
            word.start_seconds - last.end_seconds >= SEGMENT_PAUSE_SECONDS
                || word.end_seconds - first.start_seconds > MAX_SEGMENT_SECONDS
                || chars + word.text.len() > MAX_SEGMENT_CHARS
        });
        if split {
            groups.push(vec![word]);
        } else if let Some(group) = groups.last_mut() {
            group.push(word);
        }
    }
    groups
        .into_iter()
        .enumerate()
        .filter_map(|(id, group)| {
            let (first, last) = (group.first()?, group.last()?);
            Some(Segment {
                id,
                start: seconds(first.start_seconds),
                end: seconds(last.end_seconds),
                text: group
                    .iter()
                    .map(|word| word.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            })
        })
        .collect()
}

/// Renders segments as a `SubRip` (SRT) document.
pub(crate) fn srt(segments: &[Segment]) -> String {
    let mut out = String::new();
    for (index, segment) in segments.iter().enumerate() {
        let _ = write!(
            out,
            "{}\n{} --> {}\n{}\n\n",
            index + 1,
            clock(segment.start, ','),
            clock(segment.end, ','),
            segment.text
        );
    }
    out
}

/// Renders segments as a `WebVTT` document.
pub(crate) fn vtt(segments: &[Segment]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for segment in segments {
        let _ = write!(
            out,
            "{} --> {}\n{}\n\n",
            clock(segment.start, '.'),
            clock(segment.end, '.'),
            segment.text
        );
    }
    out
}

/// Rounds engine seconds to whole milliseconds for stable JSON.
fn seconds(value: f32) -> f64 {
    (f64::from(value.max(0.0)) * 1_000.0).round() / 1_000.0
}

/// Formats seconds as `HH:MM:SS<separator>mmm`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn clock(value: f64, separator: char) -> String {
    let total_ms = (value.max(0.0) * 1_000.0).round() as u64;
    format!(
        "{:02}:{:02}:{:02}{separator}{:03}",
        total_ms / 3_600_000,
        total_ms / 60_000 % 60,
        total_ms / 1_000 % 60,
        total_ms % 1_000
    )
}

#[cfg(test)]
mod tests {
    use impossible_voice_stt::{TimedTranscript, Word};

    use super::{VerboseTranscription, segments, srt, vtt};

    fn word(text: &str, start_seconds: f32, end_seconds: f32) -> Word {
        Word {
            text: text.to_owned(),
            start_seconds,
            end_seconds,
        }
    }

    fn transcript(words: Vec<Word>) -> TimedTranscript {
        TimedTranscript {
            text: words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            duration_seconds: 3_725.5,
            words,
        }
    }

    #[test]
    fn pauses_split_segments_and_render_as_subtitles() {
        let timed = transcript(vec![
            word("hello", 0.5, 0.9),
            word("there", 0.9, 1.25),
            word("goodbye", 3_723.0, 3_723.6),
            word("now", 3_723.6, 3_724.0),
        ]);
        let segments = segments(&timed);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].text, "hello there");
        assert_eq!(segments[1].id, 1);
        assert_eq!(
            srt(&segments),
            "1\n00:00:00,500 --> 00:00:01,250\nhello there\n\n\
             2\n01:02:03,000 --> 01:02:04,000\ngoodbye now\n\n"
        );
        assert_eq!(
            vtt(&segments),
            "WEBVTT\n\n00:00:00.500 --> 00:00:01.250\nhello there\n\n\
             01:02:03.000 --> 01:02:04.000\ngoodbye now\n\n"
        );
    }

    #[test]
    fn long_speech_is_split_into_readable_cues() {
        let words = (0..40_u16)
            .map(|index| {
                let start = f32::from(index) * 0.3;
                word("word", start, start + 0.25)
            })
            .collect();
        let segments = segments(&transcript(words));
        assert!(segments.len() > 1);
        assert!(
            segments
                .iter()
                .all(|segment| segment.end - segment.start <= 6.0)
        );
        assert!(segments.iter().all(|segment| segment.text.len() <= 84));
    }

    #[test]
    fn missing_timings_fall_back_to_one_segment() -> Result<(), serde_json::Error> {
        let timed = TimedTranscript {
            text: "fake transcript".to_owned(),
            duration_seconds: 1.25,
            words: Vec::new(),
        };
        let body = serde_json::to_value(VerboseTranscription::new(timed, true))?;
        assert_eq!(body["task"], "transcribe");
        assert_eq!(body["language"], "english");
        assert_eq!(body["duration"], 1.25);
        assert_eq!(body["segments"][0]["start"], 0.0);
        assert_eq!(body["segments"][0]["end"], 1.25);
        assert_eq!(body["segments"][0]["text"], "fake transcript");
        assert_eq!(body["words"], serde_json::json!([]));
        let empty = TimedTranscript {
            text: String::new(),
            duration_seconds: 1.0,
            words: Vec::new(),
        };
        assert!(segments(&empty).is_empty());
        Ok(())
    }
}
