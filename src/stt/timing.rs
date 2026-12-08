//! เวลาของคำใน hypothesis เทียบกับตัวอย่างเสียงตั้งแต่ต้น segment

use whisper_rs::WhisperState;

use crate::audio::SAMPLE_RATE_HZ;

use super::stability_words_equal;

// Whisper รายงานเวลาเป็นหน่วย 10 ms และอาจคลาดเคลื่อนเล็กน้อยเมื่อ window เลื่อน
const SAMPLES_PER_TICK: usize = SAMPLE_RATE_HZ as usize / 100;
const TIMING_TOLERANCE_SAMPLES: usize = 7 * SAMPLES_PER_TICK;

#[derive(Clone, Copy, Debug)]
pub(super) struct WordSpan {
    pub(super) start: usize,
    pub(super) end: usize,
}

impl WordSpan {
    /// เทียบความทับซ้อนของเสียงโดยเผื่อความคลาดเคลื่อนของ timestamp
    fn same_occurrence(self, other: Self) -> bool {
        let overlap = self
            .end
            .min(other.end)
            .saturating_sub(self.start.max(other.start));
        let shorter = (self.end - self.start).min(other.end - other.start);
        overlap > 0
            && (overlap >= shorter.div_ceil(2)
                || (self.start.abs_diff(other.start) <= TIMING_TOLERANCE_SAMPLES
                    && self.end.abs_diff(other.end) <= TIMING_TOLERANCE_SAMPLES))
    }

    pub(super) fn ends_before(self, other: Self) -> bool {
        self.end <= other.start
    }
}

#[derive(Clone, Debug)]
pub(super) struct HypothesisWord {
    pub(super) text: String,
    pub(super) span: Option<WordSpan>,
}

impl HypothesisWord {
    /// เทียบทั้งคำและช่วงเสียงเมื่อมีเวลาที่เชื่อถือได้ครบสองฝั่ง
    pub(super) fn matches(&self, other: &Self) -> bool {
        stability_words_equal(&self.text, &other.text)
            && self
                .span
                .zip(other.span)
                .is_none_or(|(left, right)| left.same_occurrence(right))
    }
}

pub(super) fn untimed_words(hypothesis: &str) -> Vec<HypothesisWord> {
    hypothesis
        .split_whitespace()
        .map(|word| HypothesisWord {
            text: word.to_owned(),
            span: None,
        })
        .collect()
}

/// ประกอบ byte ของ token ก่อนจับคู่กับคำ เพราะ Whisper แยกหนึ่งคำเป็นหลาย token ได้
pub(super) fn time_words(
    state: &WhisperState,
    hypothesis: &str,
    token_eot: i32,
    window_start: usize,
    window_len: usize,
) -> Vec<HypothesisWord> {
    let mut words = untimed_words(hypothesis);
    if !words.is_empty()
        && let Some(spans) = collect_spans(state, &words, token_eot, window_start, window_len)
    {
        for (word, span) in words.iter_mut().zip(spans) {
            word.span = Some(span);
        }
    }
    words
}

fn collect_spans(
    state: &WhisperState,
    words: &[HypothesisWord],
    token_eot: i32,
    window_start: usize,
    window_len: usize,
) -> Option<Vec<WordSpan>> {
    let mut bytes = Vec::new();
    let mut tokens = Vec::new();
    for segment in state.as_iter() {
        for index in 0..segment.n_tokens() {
            let token = segment.get_token(index)?;
            if token.token_id() >= token_eot {
                continue;
            }
            let data = token.token_data();
            let start = usize::try_from(data.t0)
                .ok()
                .and_then(|t| t.checked_mul(SAMPLES_PER_TICK));
            let end = usize::try_from(data.t1)
                .ok()
                .and_then(|t| t.checked_mul(SAMPLES_PER_TICK));
            let span = start.zip(end).and_then(|(start, end)| {
                let clipped_end = end.min(window_len);
                (start < clipped_end && end <= window_len.saturating_add(TIMING_TOLERANCE_SAMPLES))
                    .then(|| WordSpan {
                        start: window_start.saturating_add(start),
                        end: window_start.saturating_add(clipped_end),
                    })
            });
            let byte_start = bytes.len();
            bytes.extend_from_slice(token.to_bytes().ok()?);
            tokens.push((byte_start..bytes.len(), span));
        }
    }

    let token_text = std::str::from_utf8(&bytes).ok()?;
    let mut offset = 0;
    let mut raw_words = token_text
        .split_inclusive(char::is_whitespace)
        .filter_map(|part| {
            let start = offset;
            offset += part.len();
            let word = part.trim_end();
            (!word.is_empty()).then_some((word, start..start + word.len()))
        });
    let mut spans: Vec<WordSpan> = Vec::with_capacity(words.len());
    let mut first_token = 0;
    for word in words {
        let (token_word, range) = raw_words.next()?;
        // ถ้าการกรอง marker ทำให้จำนวนคำไม่ตรง ให้ใช้การจับคู่ด้วยข้อความในรอบนี้
        if token_word != word.text && !stability_words_equal(token_word, &word.text) {
            return None;
        }
        while tokens
            .get(first_token)
            .is_some_and(|(bytes, _)| bytes.end <= range.start)
        {
            first_token += 1;
        }
        let span = tokens[first_token..]
            .iter()
            .take_while(|(bytes, _)| bytes.start < range.end)
            .filter_map(|(bytes, span)| (range.start < bytes.end).then_some(*span).flatten())
            .reduce(|left, right| WordSpan {
                start: left.start.min(right.start),
                end: left.end.max(right.end),
            })?;
        if spans
            .last()
            .is_some_and(|previous| span.start <= previous.start || span.end <= previous.end)
        {
            return None;
        }
        spans.push(span);
    }
    raw_words.next().is_none().then_some(spans)
}
