//! Reading usage out of a relayed answer: the bounded tail kept for the final
//! usage chunk, the count of the text written that stands in when no usage
//! comes, and what the answer has come to when its client leaves.

use super::*;

pub(super) const TAIL_CAP: usize = 16 * 1024;

/// The fields whose string values are generated text. A tool call's arguments
/// are output like any other text.
const TEXT_FIELDS: [&[u8]; 5] = [
    b"content",
    b"arguments",
    b"reasoning_content",
    b"reasoning",
    b"text",
];

/// The longest name in [`TEXT_FIELDS`].
const NAME_MAX: usize = 17;

/// Counts the characters of generated text in a response as it arrives,
/// however the network cuts it: a string, a name or an escape may go on in the
/// next chunk. It follows the JSON's strings rather than parsing it, so it can
/// run on every streamed chunk. A line ending, which no JSON string holds,
/// starts it afresh, so a line that is not JSON costs only itself.
#[derive(Default)]
pub(super) struct TextCounter {
    place: Place,
    /// The start of the string being read, which may name a field.
    name: [u8; NAME_MAX],
    /// Its length; past `NAME_MAX` it names no field.
    name_len: usize,
    /// Bytes of an escape still to come: its letter, then a `u`'s digits.
    escape: Escape,
    /// Characters by field, as in [`TEXT_FIELDS`].
    chars: [usize; TEXT_FIELDS.len()],
    /// Texts that were not empty, by field.
    pieces: [usize; TEXT_FIELDS.len()],
    /// The field's characters before the text being read.
    before: usize,
}

#[derive(Clone, Copy, Default)]
enum Place {
    /// Outside any string.
    #[default]
    Between,
    /// In a string that may name a field.
    Name,
    /// Past a text field's name.
    Named(usize),
    /// Past its colon.
    Value(usize),
    /// In its text.
    Text(usize),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Escape {
    #[default]
    None,
    Letter,
    Digits(u8),
}

impl TextCounter {
    /// The characters counted so far. Upstreams mirror the same reasoning
    /// under `reasoning_content` and `reasoning`, and some once more as the
    /// `text` of its details, so only the fullest of the three counts.
    pub(super) fn chars(&self) -> usize {
        Self::total(self.chars)
    }

    fn total(by_field: [usize; TEXT_FIELDS.len()]) -> usize {
        let [content, arguments, reasoning_content, reasoning, text] = by_field;
        content + arguments + reasoning_content.max(reasoning).max(text)
    }

    /// The tokens the text came to (see [`written_tokens`]).
    fn tokens(&self, limit: Option<u32>) -> u32 {
        written_tokens(self.chars(), Self::total(self.pieces), limit)
    }

    pub(super) fn push(&mut self, chunk: &[u8]) {
        let mut i = 0;
        while let Some(&b) = chunk.get(i) {
            match self.place {
                Place::Between => {
                    let Some(quote) = memchr::memchr(b'"', &chunk[i..]) else {
                        return;
                    };
                    i += quote + 1;
                    self.place = Place::Name;
                    self.name_len = 0;
                }
                Place::Name | Place::Text(_) if self.escape != Escape::None => {
                    self.escape = match self.escape {
                        Escape::Letter if b == b'u' => Escape::Digits(4),
                        Escape::Digits(n @ 2..) => Escape::Digits(n - 1),
                        _ => Escape::None,
                    };
                    i += 1;
                }
                Place::Name | Place::Text(_) => {
                    let rest = &chunk[i..];
                    let end = memchr::memchr3(b'"', b'\\', b'\n', rest);
                    let run = &rest[..end.unwrap_or(rest.len())];
                    self.read(run);
                    let Some(end) = end else { return };
                    self.end_run(rest[end]);
                    i += end + 1;
                }
                Place::Named(_) | Place::Value(_) if b == b' ' => i += 1,
                Place::Named(field) if b == b':' => {
                    self.place = Place::Value(field);
                    i += 1;
                }
                Place::Value(field) if b == b'"' => {
                    self.place = Place::Text(field);
                    self.before = self.chars[field];
                    i += 1;
                }
                // Not a name after all, or `null` or another value.
                Place::Named(_) | Place::Value(_) => self.place = Place::Between,
            }
        }
    }

    /// Part of a string, free of quotes and escapes.
    fn read(&mut self, run: &[u8]) {
        if let Place::Text(field) = self.place {
            // UTF-8 continuation bytes belong to the character before.
            self.chars[field] += run.iter().filter(|&&b| b & 0xC0 != 0x80).count();
            return;
        }
        let end = self.name_len + run.len();
        if let Some(to) = self.name.get_mut(self.name_len..end) {
            to.copy_from_slice(run);
        }
        self.name_len = end;
    }

    /// What ends a run of a string: its quote, an escape, or a line ending.
    fn end_run(&mut self, by: u8) {
        match (by, self.place) {
            (b'\\', place) => {
                self.escape = Escape::Letter;
                match place {
                    Place::Text(field) => self.chars[field] += 1,
                    // No text field's name has an escape in it.
                    _ => self.name_len = NAME_MAX + 1,
                }
            }
            (b'"', Place::Name) => {
                let name = self.name.get(..self.name_len).unwrap_or_default();
                self.place = TEXT_FIELDS
                    .iter()
                    .position(|field| *field == name)
                    .map_or(Place::Between, Place::Named);
            }
            (_, place) => {
                if let Place::Text(field) = place {
                    self.pieces[field] += usize::from(self.chars[field] > self.before);
                }
                self.place = Place::Between;
            }
        }
    }
}

/// The text of one piece of a response.
fn text_of(piece: &[u8]) -> TextCounter {
    let mut counter = TextCounter::default();
    counter.push(piece);
    counter
}

/// Characters of generated text in one piece of a response.
#[cfg(test)]
pub(super) fn delta_text_chars(piece: &[u8]) -> usize {
    text_of(piece).chars()
}

/// More characters than this for each token a request allowed are not an answer
/// of long words but one that went past the limit.
const LIMIT_CHARS: usize = 8;

/// The tokens of an answer still being written: about 4 characters each, and
/// at least one for each piece it came in. Model servers send a token or more
/// at a time, and digits or Chinese come to far less than 4 characters each.
/// Long words come to more, so the characters count up to the `limit` the
/// request set, as long as they could fit in it at all. More text than that, or
/// more pieces, say the server did not keep to it: proxies and servers have
/// names of their own for a limit, and no list of them would be whole.
pub(crate) fn written_tokens(chars: usize, pieces: usize, limit: Option<u32>) -> u32 {
    let limit = limit.filter(|limit| chars / LIMIT_CHARS <= *limit as usize);
    obleth_tokenizer::output_tokens_from_chars(chars)
        .min(limit.unwrap_or(u32::MAX))
        .max(u32::try_from(pieces).unwrap_or(u32::MAX))
}

/// What of its request the bill of an answer that stops short depends on.
#[derive(Clone, Copy)]
pub(super) struct Asked {
    pub(super) est: CostEstimate,
    /// The answer comes as events.
    pub(super) streamed: bool,
    /// Text in the answer is the model's output.
    pub(super) writes_text: bool,
    /// A completion that repeats its prompt before it goes on.
    pub(super) echo: bool,
}

/// How much of an answer has arrived, whichever way it ends: the stream that
/// relays it adds each chunk, and the settlement of a client that leaves
/// reads what there is by then.
#[derive(Default)]
pub(super) struct AnswerSoFar {
    tail: Vec<u8>,
    text: TextCounter,
    /// Of a request that is only read, whose usage is this one's to find.
    stated: Option<StatedForAll>,
}

/// An [`AnswerSoFar`] in both hands. Never locked across an await, so the lock
/// is free whenever the stream is dropped.
#[derive(Clone, Default)]
pub(super) struct SharedAnswer(Arc<std::sync::Mutex<AnswerSoFar>>);

impl SharedAnswer {
    /// The answer to a request that is only read ([`RequestKind::Reading`],
    /// [`RequestKind::Pairs`]).
    pub(super) fn of_a_read() -> Self {
        Self(Arc::new(std::sync::Mutex::new(AnswerSoFar::of_a_read())))
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, AnswerSoFar> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl AnswerSoFar {
    fn of_a_read() -> Self {
        Self {
            stated: Some(StatedForAll::default()),
            ..Self::default()
        }
    }

    /// Texts that were not empty so far.
    pub(super) fn pieces(&self) -> usize {
        TextCounter::total(self.text.pieces)
    }

    pub(super) fn push(&mut self, chunk: &[u8]) {
        append_tail(&mut self.tail, chunk);
        self.text.push(chunk);
        if let Some(stated) = self.stated.as_mut() {
            stated.push(chunk);
        }
    }

    /// What the answer to a request that is only read states of its usage.
    pub(super) fn read_usage(&self) -> Option<UpstreamUsage> {
        self.stated.as_ref()?.usage
    }

    pub(super) fn tail(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.tail)
    }

    /// Characters of generated text so far.
    pub(super) fn chars(&self) -> usize {
        self.text.chars()
    }

    /// The usage of an answer that stops here. A count the upstream has
    /// stated stands, with the text written after it: servers that report
    /// usage as they go do so on every chunk, others only once at the start.
    /// Without one, the estimate stands in for the prompt and the text for the
    /// output.
    ///
    /// Of several answers in one stream, vLLM's usage on each chunk states
    /// only the one the chunk is about, and its prompt; only the usage at the
    /// end is of them all. So before that one, what is stated is no more than
    /// the least it can be.
    pub(super) fn usage(&self, asked: &Asked) -> UpstreamUsage {
        let est = asked.est;
        if self.stated.is_some() {
            let counted = UpstreamUsage::uncached(est.input_tokens, 0);
            return self.read_usage().unwrap_or(counted);
        }
        let tail = self.tail();
        let one_of_many =
            |end: usize| asked.streamed && est.answers > 1 && !states_the_whole(&tail, end);
        let (input, cached) = match last_stated(&tail, "prompt_tokens") {
            Some((n, usage, end)) => {
                let list = one_of_many(end) && est.longest_prompt < est.input_tokens;
                let input = if list { n.max(est.input_tokens) } else { n };
                (input, cached_prompt_tokens(&usage) as u32)
            }
            None => (est.input_tokens, 0),
        };
        let counted = |text: &TextCounter, limit| match asked.writes_text {
            true => text.tokens(limit),
            false => 0,
        };
        let echoed = if asked.echo { est.input_tokens } else { 0 };
        let limit = est.output_limit;
        let with_echo = limit.map(|limit| limit.saturating_add(echoed));
        let whole = counted(&self.text, with_echo).saturating_sub(echoed);
        let output = match last_stated(&tail, "completion_tokens") {
            // The rest of its event is covered by the count.
            Some((n, _, end)) => {
                let after = tail[end..]
                    .find('\n')
                    .map_or("", |line| &tail[end + line..]);
                let rest = limit.map(|limit| limit.saturating_sub(n));
                let stated = n.saturating_add(counted(&text_of(after.as_bytes()), rest));
                if one_of_many(end) {
                    stated.max(whole)
                } else {
                    stated
                }
            }
            None => whole,
        };
        UpstreamUsage::new(input, output, cached)
    }
}

/// The usage a JSON answer states for the whole request, wherever it is: the
/// `usage` beside the results, or SGLang's `meta_info` for a classification.
/// vLLM puts it before a rerank's results, which can be long, and SGLang gives
/// each of those a count of its own and the request none. Follows the JSON as it arrives, as [`TextCounter`] does.
#[derive(Default)]
struct StatedForAll {
    depth: usize,
    in_string: bool,
    escaped: bool,
    /// The last string of the answer's own object, up to one byte more than
    /// the name looked for.
    name: Vec<u8>,
    /// Past one of [`USAGE_NAMES`] and its colon.
    named: bool,
    /// The usage object being read.
    object: Option<Vec<u8>>,
    usage: Option<UpstreamUsage>,
}

const USAGE_NAMES: [&[u8]; 2] = [b"usage", b"meta_info"];

/// The longest of [`USAGE_NAMES`].
const USAGE_NAME_MAX: usize = 9;

/// The longest usage object read; servers' are a few hundred bytes.
const USAGE_MAX: usize = 4 * 1024;

impl StatedForAll {
    fn push(&mut self, chunk: &[u8]) {
        for &b in chunk {
            if let Some(object) = self.object.as_mut() {
                object.push(b);
                if object.len() > USAGE_MAX {
                    self.object = None;
                }
            }
            if self.in_string {
                match b {
                    _ if self.escaped => self.escaped = false,
                    b'\\' => self.escaped = true,
                    b'"' => self.in_string = false,
                    _ if self.depth == 1 && self.name.len() <= USAGE_NAME_MAX => self.name.push(b),
                    _ => {}
                }
                continue;
            }
            match b {
                b'"' => {
                    self.in_string = true;
                    self.named = false;
                    self.name.clear();
                }
                b':' if self.depth == 1 => self.named = USAGE_NAMES.contains(&self.name.as_slice()),
                b'{' | b'[' => {
                    if b == b'{' && self.named {
                        self.object = Some(vec![b]);
                    }
                    self.named = false;
                    // What is in a list at the top is not about the request.
                    self.depth += if b == b'[' && self.depth == 0 { 2 } else { 1 };
                }
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 1 {
                        self.name.clear();
                        if let Some(object) = self.object.take() {
                            self.usage = usage_of_a_read(&object).or(self.usage);
                        }
                    }
                }
                b',' => self.named = false,
                _ => {}
            }
        }
    }
}

/// The usage of a request that writes nothing: its prompt's count or, where a
/// server gives only a total, that.
fn usage_of_a_read(object: &[u8]) -> Option<UpstreamUsage> {
    let usage: serde_json::Value = serde_json::from_slice(object).ok()?;
    let count = |key: &str| u32::try_from(usage.get(key)?.as_u64()?).ok();
    let prompt = count("prompt_tokens");
    let input = prompt
        .filter(|n| *n > 0)
        .or(count("total_tokens"))
        .or(prompt)?;
    let output = count("completion_tokens").unwrap_or(0);
    let cached = cached_prompt_tokens(&usage) as u32;
    Some(UpstreamUsage::new(input, output, cached))
}

/// Whether the event around `at` is about no one answer: it lists no choices.
fn states_the_whole(tail: &str, at: usize) -> bool {
    let start = tail[..at].rfind('\n').map_or(0, |line| line + 1);
    let end = tail[at..].find('\n').map_or(tail.len(), |line| at + line);
    let data = tail[start..end].trim();
    let data = data.strip_prefix("data:").unwrap_or(data);
    serde_json::from_str::<serde_json::Value>(data).is_ok_and(|event| {
        let choices = event.get("choices").and_then(serde_json::Value::as_array);
        choices.is_none_or(|choices| choices.is_empty())
    })
}

/// The last count of `key` a response tail states, with the usage object it is
/// in and where that ends. Past an event cut off at the end of the tail to the
/// one before it. A 0 is a placeholder some servers send until they know.
fn last_stated(tail: &str, key: &str) -> Option<(u32, serde_json::Value, usize)> {
    let quoted = format!("\"{key}\"");
    let mut end = tail.len();
    while let Some(at) = tail[..end].rfind(&quoted) {
        let stated = enclosing_json_object(tail, at).and_then(|object| {
            let usage: serde_json::Value = serde_json::from_str(object).ok()?;
            let count = u32::try_from(usage.get(key)?.as_u64()?).ok()?;
            let object_end = object.as_ptr() as usize - tail.as_ptr() as usize + object.len();
            (count > 0).then_some((count, usage, object_end))
        });
        if stated.is_some() {
            return stated;
        }
        end = at;
    }
    None
}

/// Append a chunk to the rolling response tail, keeping only the last
/// `TAIL_CAP` bytes. Works on raw bytes with `copy_within` so a long stream
/// never re-allocates per chunk; the one UTF-8 conversion happens at stream
/// end (a partial char at the buffer start is replaced lossily there, which is
/// harmless — `extract_usage` only reads the usage object near the end).
pub(super) fn append_tail(tail: &mut Vec<u8>, chunk: &[u8]) {
    if chunk.len() >= TAIL_CAP {
        tail.clear();
        tail.extend_from_slice(&chunk[chunk.len() - TAIL_CAP..]);
        return;
    }
    let overflow = (tail.len() + chunk.len()).saturating_sub(TAIL_CAP);
    if overflow > 0 {
        tail.copy_within(overflow.., 0);
        tail.truncate(tail.len() - overflow);
    }
    tail.extend_from_slice(chunk);
}

/// The usage the (possibly streamed) response tail reports: the counts of the
/// last usage object in it, read together. `None` when the upstream reported
/// none, or when that last object is cut off, malformed, or only part of the
/// usage (see [`reported_usage`]); the caller then falls back to its estimate.
///
/// The last usage object is the one around the tail's last `prompt_tokens` or
/// `completion_tokens` key, so a stream that reports usage on several chunks
/// never pairs one chunk's prompt count with another chunk's output or cache
/// detail. Embedding responses report `prompt_tokens` (and `total_tokens`)
/// but no `completion_tokens`; those are input-only usage.
pub(super) fn extract_usage(tail: &str) -> Option<UpstreamUsage> {
    let at = ["\"prompt_tokens\"", "\"completion_tokens\""]
        .iter()
        .filter_map(|key| tail.rfind(key))
        .max()?;
    let usage = serde_json::from_str(enclosing_json_object(tail, at)?).ok()?;
    reported_usage(&usage)
}

/// What a response tail states of its usage when no one object states it
/// whole: some upstreams send the prompt's count in one event and the
/// output's in the next. Each is the last count of its kind, when that one is
/// a whole number.
pub(super) fn stated_counts(tail: &str) -> StatedCounts {
    let last = |key: &str| -> Option<(u32, serde_json::Value)> {
        let at = tail.rfind(&format!("\"{key}\""))?;
        let usage: serde_json::Value =
            serde_json::from_str(enclosing_json_object(tail, at)?).ok()?;
        let count = u32::try_from(usage.get(key)?.as_u64()?).ok()?;
        Some((count, usage))
    };
    StatedCounts {
        input: last("prompt_tokens").map(|(n, usage)| (n, cached_prompt_tokens(&usage) as u32)),
        output: last("completion_tokens").map(|(n, _)| n),
    }
}

/// The JSON object that byte offset `at` sits in: from the nearest `{` before
/// it that is still open there, through its matching `}`. The backward walk
/// counts braces only (a usage object's keys hold none); the forward walk
/// skips string contents. `None` when either end is outside `text`.
fn enclosing_json_object(text: &str, at: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut start = None;
    for i in (0..at).rev() {
        match bytes[i] {
            b'}' => depth += 1,
            b'{' if depth == 0 => {
                start = Some(i);
                break;
            }
            b'{' => depth -= 1,
            _ => {}
        }
    }
    let start = start?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, &b) in bytes[start..].iter().enumerate() {
        if in_string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[start..=start + offset]);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::lifecycle_tests::{content_event, sse};

    /// The tail of a streamed chat completion: one content chunk, the final
    /// usage-only chunk carrying `usage`, then `[DONE]`.
    fn stream_tail(usage: serde_json::Value) -> String {
        let content = serde_json::json!({
            "object": "chat.completion.chunk",
            "choices": [{ "index": 0, "delta": { "content": "hi" } }],
        });
        let last = serde_json::json!({
            "object": "chat.completion.chunk", "choices": [], "usage": usage,
        });
        format!("data: {content}\n\ndata: {last}\n\ndata: [DONE]\n\n")
    }

    #[test]
    fn append_tail_keeps_last_cap_bytes() {
        use super::{append_tail, extract_usage, UpstreamUsage, TAIL_CAP};
        let mut tail = Vec::new();
        // Small chunks accumulate verbatim.
        append_tail(&mut tail, b"hello ");
        append_tail(&mut tail, b"world");
        assert_eq!(tail, b"hello world");
        // Filling past the cap keeps only the newest TAIL_CAP bytes.
        append_tail(&mut tail, &vec![b'x'; TAIL_CAP]);
        assert_eq!(tail.len(), TAIL_CAP);
        assert!(tail.iter().all(|b| *b == b'x'));
        // A usage blob appended at the end survives intact and parses.
        append_tail(
            &mut tail,
            br#"{"usage":{"prompt_tokens":12,"completion_tokens":34}}"#,
        );
        assert_eq!(tail.len(), TAIL_CAP);
        assert_eq!(
            extract_usage(&String::from_utf8_lossy(&tail)),
            Some(UpstreamUsage::uncached(12, 34))
        );
        // A chunk larger than the cap replaces the buffer with its own tail.
        append_tail(&mut tail, &vec![b'y'; TAIL_CAP * 2]);
        assert_eq!(tail.len(), TAIL_CAP);
        assert!(tail.iter().all(|b| *b == b'y'));
    }

    #[test]
    fn delta_text_counting_handles_escapes_multibyte_and_null() {
        let e = sse(serde_json::json!({
            "choices": [{ "delta": { "content": "a\"b\né", "reasoning_content": "hm" } }],
        }));
        // a " b \n é = 5, plus "hm" = 2.
        assert_eq!(delta_text_chars(e.as_bytes()), 7);
        let null = content_event("");
        assert_eq!(delta_text_chars(null.as_bytes()), 0);
        assert_eq!(delta_text_chars(br#"{"content": null}"#), 0);
        let call = sse(serde_json::json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": 0,
                "function": { "arguments": "{\"q\":1}" } }] } }],
        }));
        assert_eq!(delta_text_chars(call.as_bytes()), 7);
    }

    #[test]
    fn delta_text_counting_does_not_double_count_mirrored_reasoning() {
        // Some upstreams echo the same reasoning text under both
        // `reasoning_content` and `reasoning` in one delta. Only
        // `reasoning_content` should count.
        let e = sse(serde_json::json!({
            "choices": [{
                "delta": {
                    "content": "hi",
                    "reasoning_content": "thinking",
                    "reasoning": "thinking",
                },
            }],
        }));
        // "hi" = 2, plus "thinking" once = 8.
        assert_eq!(delta_text_chars(e.as_bytes()), 10);

        // Without `reasoning_content`, `reasoning` still counts on its own.
        let fallback = sse(serde_json::json!({
            "choices": [{ "delta": { "reasoning": "thinking" } }],
        }));
        assert_eq!(delta_text_chars(fallback.as_bytes()), 8);
    }

    /// A stream counts the same however the network cuts it.
    #[test]
    fn text_counts_whole_wherever_it_is_cut() {
        let events = [
            serde_json::json!({ "choices": [{ "index": 1, "delta": {
                "content": "a\"b\\\né \u{1f600}", "reasoning": null } }] }),
            serde_json::json!({ "choices": [{ "delta": {
                "reasoning_content": "hmm", "reasoning": "hmm" } }] }),
            serde_json::json!({ "choices": [{ "delta": { "tool_calls": [{ "function": {
                "name": "content", "arguments": "{\"content\": \"x\"}" } }] } }] }),
            serde_json::json!({ "choices": [{ "text": "text" }] }),
        ];
        let mut wire: String = events.iter().map(|e| sse(e.clone())).collect();
        // Python's spacing and escapes; and a comment with an odd quote.
        wire.push_str(": it\"s alive\n\n");
        wire.push_str(
            "data: {\"choices\": [{\"delta\": {\"content\": \"\\u00e9\\\"ok\"}}]}\r\n\r\n",
        );
        // a " b \ \n é space and the emoji; the mirrored reasoning is
        // shorter than the "text"; the arguments; é " o k.
        let chars = 8 + 4 + 16 + 4;
        assert_eq!(delta_text_chars(wire.as_bytes()), chars);
        for size in 1..60 {
            let mut counter = TextCounter::default();
            wire.as_bytes().chunks(size).for_each(|c| counter.push(c));
            assert_eq!(counter.chars(), chars, "in pieces of {size}");
        }
    }

    /// A streamed answer to a prompt estimated at 30.
    fn asked() -> Asked {
        Asked {
            est: CostEstimate {
                input_tokens: 30,
                longest_prompt: 30,
                answers: 1,
                ..Default::default()
            },
            streamed: true,
            writes_text: true,
            echo: false,
        }
    }

    /// What an answer that stops after `wire` is billed.
    fn stops(wire: &str, asked: &Asked) -> UpstreamUsage {
        let mut answer = AnswerSoFar::default();
        wire.as_bytes().chunks(7).for_each(|c| answer.push(c));
        answer.usage(asked)
    }

    fn so_far(wire: &str) -> UpstreamUsage {
        stops(wire, &asked())
    }

    /// Long words come to more tokens by their characters than were written.
    /// The bill stops at the limit the request set, but not below what the
    /// server stated or the pieces it sent, which say it went past that.
    #[test]
    fn text_counts_up_to_the_limit_of_the_request() {
        let mut limited = asked();
        limited.est.output_limit = Some(10);
        let long = content_event(&"x".repeat(80));
        let short = content_event("x");
        let stated = |n: u32| {
            format!("data: {{\"usage\":{{\"prompt_tokens\":9,\"completion_tokens\":{n}}}}}\n\n")
        };
        for (wire, unlimited, output) in [
            (long.clone(), 20, 10),
            (short.repeat(6), 6, 6),
            (short.repeat(25), 25, 25),
            (
                format!("{}{}", stated(4), content_event(&"x".repeat(40))),
                14,
                10,
            ),
            // More text than ten tokens could be, in one piece.
            (content_event(&"x".repeat(32_000)), 8_000, 8_000),
            (format!("{}{long}", stated(12)), 32, 32),
            (format!("{long}{}", stated(12)), 12, 12),
        ] {
            assert_eq!(so_far(&wire).output, unlimited, "{wire:.90}");
            assert_eq!(stops(&wire, &limited).output, output, "{wire:.90}");
        }
        // The prompt a completion repeats is not part of what it may write.
        limited.echo = true;
        let wire = format!("{}{long}", content_event(&"p".repeat(120)));
        assert_eq!(stops(&wire, &limited).output, 10);
    }

    /// The usage of a request that is only read is the one beside the results,
    /// before or after them, however long they are and however it is cut.
    #[test]
    fn a_request_that_is_only_read_takes_the_usage_beside_the_results() {
        let mut read = asked();
        read.streamed = false;
        let result = serde_json::json!({
            "document": {"text": "\"usage\":{\"prompt_tokens\":1} ".repeat(40)},
            "usage": {"prompt_tokens": 3}, "meta_info": {"prompt_tokens": 5},
        });
        let results = serde_json::to_string(&vec![result; 40]).unwrap();
        assert!(results.len() > 2 * TAIL_CAP);
        let whole = r#""usage": {"prompt_tokens":5000,"total_tokens":5000}"#;
        let total = r#""usage":{"total_tokens":5000}"#;
        let zero = r#""usage":{"prompt_tokens":0,"total_tokens":5000,"completion_tokens":0}"#;
        for (wire, input) in [
            (format!(r#"{{"id":"a",{whole},"results":{results}}}"#), 5000),
            (format!(r#"{{"id":"a",{total},"results":{results}}}"#), 5000),
            (format!(r#"{{"results":{results},{zero}}}"#), 5000),
            (
                r#"{"embedding":[0.5],"meta_info":{"id":"a","prompt_tokens":5000}}"#.into(),
                5000,
            ),
            // Counts of single results only, and none.
            (format!(r#"{{"results":{results}}}"#), 30),
            (results.clone(), 30),
            (r#"[{"usage":{"prompt_tokens":3}}]"#.into(), 30),
            (
                r#"{"usage":null,"object":"usage","x":{"prompt_tokens":3}}"#.into(),
                30,
            ),
            (r#"{"usage":{"prompt_tokens":3"#.into(), 30),
        ] {
            for size in [1, 7, wire.len()] {
                let mut answer = AnswerSoFar::of_a_read();
                wire.as_bytes().chunks(size).for_each(|c| answer.push(c));
                let usage = answer.usage(&read);
                assert_eq!(
                    usage,
                    UpstreamUsage::uncached(input, 0),
                    "{size} {wire:.70}"
                );
            }
        }
    }

    #[test]
    fn an_answer_that_stops_takes_the_last_whole_count_and_the_text_after_it() {
        let text = content_event(&"x".repeat(40));
        let counted = r#"data: {"choices":[{"delta":{"content":"yyyy"}}],"usage":{"prompt_tokens":9,"completion_tokens":3}}"#;
        assert_eq!(so_far(&text), UpstreamUsage::uncached(30, 10));
        assert_eq!(so_far(counted), UpstreamUsage::uncached(9, 3));
        assert_eq!(
            so_far(&format!("{text}{counted}\n\n{text}")),
            UpstreamUsage::uncached(9, 13)
        );
        // The last event is cut off in its usage: the one before it, and the
        // text of the one cut off.
        assert_eq!(
            so_far(&format!("{counted}\n\n{}", &counted[..counted.len() - 4])),
            UpstreamUsage::uncached(9, 4)
        );
        // Each count on its own.
        let prompt = r#"data: {"usage":{"prompt_tokens":12}}"#;
        assert_eq!(
            so_far(&format!("{prompt}\n\n{text}")),
            UpstreamUsage::uncached(12, 10)
        );
        // Usage that has left the tail no longer counts; all the text does.
        let long = content_event(&"x".repeat(2 * TAIL_CAP));
        assert_eq!(
            so_far(&format!("{counted}\n\n{long}")),
            UpstreamUsage::uncached(30, (2 * TAIL_CAP as u32 + 4) / 4)
        );
        // Where the text is not the model's.
        let mut rerank = AnswerSoFar::default();
        rerank.push(br#"{"results":[{"document":{"text":"one two"}}]"#);
        let no_text = Asked {
            writes_text: false,
            ..asked()
        };
        assert_eq!(rerank.usage(&no_text), UpstreamUsage::uncached(30, 0));
    }

    /// Three digits in three events are three tokens, though only three
    /// characters; an empty text is none.
    #[test]
    fn each_piece_of_text_is_at_least_a_token() {
        let events = |texts: &[&str]| texts.iter().map(|t| content_event(t)).collect::<String>();
        assert_eq!(so_far(&events(&["1", "2", "", "3"])).output, 3);
        assert_eq!(so_far(&events(&["", ""])).output, 0);
        assert_eq!(so_far(&events(&["word word word word ", "x"])).output, 5);
    }

    /// Usage on a chunk of one answer among several is that answer's alone,
    /// and so is the prompt of one in a list.
    #[test]
    fn usage_of_one_answer_among_many_is_not_the_whole() {
        let event = |choices: serde_json::Value, input: u32, output: u32| {
            sse(serde_json::json!({ "choices": choices, "usage": {
                "prompt_tokens": input, "completion_tokens": output } }))
        };
        let answer = |index: u32| serde_json::json!([{ "index": index, "text": "x".repeat(400) }]);
        let chunks: String = (0..3).map(|i| event(answer(i), 10, 100)).collect();
        let mut three = asked();
        three.est.answers = 3;
        assert_eq!(stops(&chunks, &three), UpstreamUsage::uncached(10, 300));
        // Three prompts of 10.
        three.est.longest_prompt = 10;
        assert_eq!(stops(&chunks, &three), UpstreamUsage::uncached(30, 300));
        let whole = chunks.clone() + &event(serde_json::json!([]), 29, 290);
        assert_eq!(stops(&whole, &three), UpstreamUsage::uncached(29, 290));
        assert_eq!(stops(&chunks, &asked()), UpstreamUsage::uncached(10, 100));
    }

    /// A completion that repeats its prompt wrote only what comes after it.
    #[test]
    fn an_echoed_prompt_is_not_output() {
        let echo = Asked {
            echo: true,
            ..asked()
        };
        let prompt = content_event(&"x".repeat(120));
        assert_eq!(stops(&prompt, &echo), UpstreamUsage::uncached(30, 0));
        let more = prompt + &content_event(&"y".repeat(40));
        assert_eq!(stops(&more, &echo), UpstreamUsage::uncached(30, 10));
    }

    #[test]
    fn stream_tail_usage_reads_cached_prompt_tokens() {
        let tail = stream_tail(serde_json::json!({
            "prompt_tokens": 2048, "total_tokens": 2098, "completion_tokens": 50,
            "prompt_tokens_details": { "cached_tokens": 1536 },
        }));
        assert_eq!(
            extract_usage(&tail),
            Some(UpstreamUsage::new(2048, 50, 1536))
        );
    }

    #[test]
    fn stream_tail_usage_without_cache_detail_is_unchanged() {
        let null = stream_tail(serde_json::json!({
            "prompt_tokens": 20, "total_tokens": 25, "completion_tokens": 5,
            "prompt_tokens_details": null,
        }));
        assert_eq!(extract_usage(&null), Some(UpstreamUsage::uncached(20, 5)));
        let absent = stream_tail(serde_json::json!({
            "prompt_tokens": 20, "total_tokens": 25, "completion_tokens": 5,
        }));
        assert_eq!(extract_usage(&absent), Some(UpstreamUsage::uncached(20, 5)));
        let no_count = stream_tail(serde_json::json!({
            "prompt_tokens": 20, "completion_tokens": 5,
            "prompt_tokens_details": { "audio_tokens": 0 },
        }));
        assert_eq!(
            extract_usage(&no_count),
            Some(UpstreamUsage::uncached(20, 5))
        );
    }

    #[test]
    fn stream_tail_cache_detail_comes_from_the_final_usage_object() {
        // Usage on every chunk (continuous usage stats): only the last chunk's
        // cache detail may pair with the last chunk's prompt count, even when
        // that last chunk reports none and an earlier one did.
        let early = serde_json::json!({
            "choices": [{ "index": 0, "delta": { "content": "x" } }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 1,
                       "prompt_tokens_details": { "cached_tokens": 8 } },
        });
        let last = serde_json::json!({
            "choices": [],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2, "prompt_tokens_details": null },
        });
        let tail = format!("data: {early}\n\ndata: {last}\n\ndata: [DONE]\n\n");
        assert_eq!(extract_usage(&tail), Some(UpstreamUsage::uncached(10, 2)));

        // Key order does not matter: details before the prompt count still
        // belong to the same object.
        let reordered = r#"data: {"choices":[],"usage":{"prompt_tokens_details":{"cached_tokens":3},"completion_tokens":2,"prompt_tokens":10}}"#;
        assert_eq!(extract_usage(reordered), Some(UpstreamUsage::new(10, 2, 3)));
    }

    /// Settlement for a clean stream whose tail is `tail`, with 28 characters
    /// of text streamed: reported usage, or what can be told without it.
    fn settled_tokens(tail: &str) -> UpstreamUsage {
        let est = CostEstimate {
            input_tokens: 30,
            estimated_output_tokens: 8192,
            open_ended: false,
            ..Default::default()
        };
        drained_settlement(200, None, extract_usage(tail), stated_counts(tail), 28, est).tokens
    }

    /// The prompt's estimate and the 28 characters streamed.
    const COUNTED: UpstreamUsage = UpstreamUsage::uncached(30, 7);

    #[test]
    fn a_null_output_count_is_not_read_from_the_next_number() {
        // `total_tokens` after a `null` output count is not the output.
        let tail = r#"data: {"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":null,"total_tokens":25}}"#;
        assert_eq!(extract_usage(tail), None);
        // The prompt's count stands; the output is counted from the text.
        assert_eq!(settled_tokens(tail), UpstreamUsage::uncached(20, 7));
    }

    #[test]
    fn a_clean_stream_with_its_usage_in_two_events_settles_with_both() {
        // One event reports the prompt, a later one the output: neither is a
        // whole usage object.
        let tail = concat!(
            r#"data: {"choices":[],"usage":{"prompt_tokens":10}}"#,
            "\n\n",
            r#"data: {"choices":[],"usage":{"completion_tokens":7,"total_tokens":17}}"#,
            "\n\n",
            "data: [DONE]\n\n",
        );
        assert_eq!(extract_usage(tail), None);
        assert_eq!(settled_tokens(tail), UpstreamUsage::uncached(10, 7));
        // A prompt-only object whose total implies output is partial too.
        let total = r#"data: {"choices":[],"usage":{"prompt_tokens":10,"total_tokens":17}}"#;
        assert_eq!(extract_usage(total), None);
    }

    #[test]
    fn a_truncated_final_usage_event_is_not_read() {
        // Cut off at the end of the tail: no guess from its first counts,
        // and no fall-back to an earlier event's partial counts.
        let tail = concat!(
            r#"data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":1}}"#,
            "\n\n",
            r#"data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,"prompt_tokens_details":{"cached_tok"#,
        );
        assert_eq!(extract_usage(tail), None);
        assert_eq!(settled_tokens(tail), COUNTED);
        // Malformed counts are not usage either.
        for usage in [
            serde_json::json!({ "prompt_tokens": "10", "completion_tokens": 2 }),
            serde_json::json!({ "prompt_tokens": 10, "completion_tokens": -2 }),
            serde_json::json!({ "prompt_tokens": 10, "completion_tokens": 2.5 }),
            serde_json::json!({ "prompt_tokens": 1u64 << 40, "completion_tokens": 2 }),
        ] {
            assert_eq!(extract_usage(&stream_tail(usage.clone())), None, "{usage}");
        }
    }

    #[test]
    fn zero_output_and_input_only_usage_are_read() {
        let zero = stream_tail(serde_json::json!({
            "prompt_tokens": 10, "completion_tokens": 0, "total_tokens": 10,
        }));
        assert_eq!(extract_usage(&zero), Some(UpstreamUsage::uncached(10, 0)));
        assert_eq!(settled_tokens(&zero), UpstreamUsage::uncached(10, 0));
        // An embedding response: prompt tokens only, with or without a total.
        let embedding = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.1,-0.2]}],"usage":{"prompt_tokens":12,"total_tokens":12}}"#;
        assert_eq!(
            extract_usage(embedding),
            Some(UpstreamUsage::uncached(12, 0))
        );
        let bare = r#"{"data":[],"usage":{"prompt_tokens":12}}"#;
        assert_eq!(extract_usage(bare), Some(UpstreamUsage::uncached(12, 0)));
    }
}
