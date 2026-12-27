//! Token counting and output estimation.
//!
//! Fairshare is measured in tokens, so admission needs a cost estimate *before*
//! the upstream runs. We expose a trait so a precise BPE tokenizer (tiktoken /
//! HF `tokenizers`) can replace the heuristic without touching the data plane.
//!
//! The default [`HeuristicTokenizer`] needs no model files and is dependency
//! light: ~4 chars/token, which is close enough for budget *reservation*. The
//! true cost is always reconciled from the upstream's reported usage afterward,
//! so estimation error only affects admission, not billing. An upstream that
//! reports no usage is the exception: then the estimate is what is billed.

use serde_json::Value;

/// What a request asks for, as far as counting it goes. The same field means
/// different work on different endpoints: `input` is text to embed or to
/// speak, `n` is answers of a chat and pictures of an image request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    /// One conversation, answered `n` times.
    Chat,
    /// A `prompt` or a list of them, each answered `n` (or `best_of`) times.
    Completion,
    /// An `input` or a list of them that is read and answered without output
    /// tokens: embeddings, moderation, classification, pooling.
    Reading,
    /// A query that is read with each of a list of documents, and no output
    /// tokens: reranking and scoring.
    Pairs,
    /// Everything else. Images, speech and video are billed by what they
    /// make, so their `n` and `input` are not tokens. The estimate is one
    /// prompt and one answer, whatever the body holds.
    Other,
}

/// Estimated cost of a request, in tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CostEstimate {
    /// Every prompt of the request together.
    pub input_tokens: u32,
    /// Every answer of the request together.
    pub estimated_output_tokens: u32,
    /// The request named no output cap (`max_tokens`, `max_completion_tokens`),
    /// so `estimated_output_tokens` is a guess from its input, not a ceiling.
    pub open_ended: bool,
    /// The longest single prompt, of what a server is sure to read. A list of
    /// prompts is many sequences, each with a context window of its own, so
    /// this and not `input_tokens` is what a window is compared with.
    pub longest_prompt: u32,
    /// How many answers the request asks for. 0 reads as 1.
    pub answers: u32,
    /// The most the request lets its answers write together, as it states it:
    /// `estimated_output_tokens` stops at a ceiling and this does not. `None`
    /// when it states no limit, or none to rely on (see [`stated_limit`]).
    pub output_limit: Option<u32>,
}

impl CostEstimate {
    /// Total tokens to reserve up front (input is certain, output is a ceiling).
    pub fn total(&self) -> u32 {
        self.input_tokens
            .saturating_add(self.estimated_output_tokens)
    }

    /// Tokens to hold against a cumulative budget while the request runs. A
    /// request that names an output cap holds its estimate. One that names
    /// none may write as much as one naming the largest cap, so it holds as
    /// much for each answer: its small guess let requests in parallel pass a
    /// cap together.
    pub fn budget_hold(&self) -> u32 {
        if self.open_ended {
            self.input_tokens
                .saturating_add(MAX_OUTPUT_CEILING.saturating_mul(self.answers.max(1)))
        } else {
            self.total()
        }
    }
}

/// Strategy for counting input tokens and estimating output tokens.
pub trait Tokenizer: Send + Sync {
    fn count_text(&self, text: &str) -> u32;

    /// Estimate cost from a parsed OpenAI-style chat completions body.
    fn estimate_request(&self, body: &Value) -> CostEstimate {
        self.estimate(RequestKind::Chat, body)
    }

    /// The input tokens a model with this context window reads of a body, when
    /// its server cuts each prompt to the window rather than refuse it.
    fn input_within(&self, kind: RequestKind, body: &Value, window: u32) -> u32 {
        count_prompts(self, kind, body, window).tokens
    }

    /// Estimate cost from a parsed body of the given kind.
    fn estimate(&self, kind: RequestKind, body: &Value) -> CostEstimate {
        let prompts = count_prompts(self, kind, body, u32::MAX);
        let answers = match kind {
            RequestKind::Chat => asked_for(body, "n"),
            RequestKind::Completion => asked_for(body, "n")
                .max(asked_for(body, "best_of"))
                .saturating_mul(prompts.count.max(1)),
            RequestKind::Reading | RequestKind::Pairs | RequestKind::Other => 1,
        };
        let (each, open_ended) = match kind {
            RequestKind::Reading | RequestKind::Pairs => (0, false),
            _ => estimate_output_tokens(body, prompts.longest),
        };
        CostEstimate {
            input_tokens: prompts.tokens,
            estimated_output_tokens: each.saturating_mul(answers),
            open_ended,
            longest_prompt: prompts.longest,
            answers,
            output_limit: stated_limit(body).map(|each| each.saturating_mul(answers)),
        }
    }
}

/// Cheap, model-free estimator. Good enough for admission; exact cost is
/// reconciled later from upstream usage.
#[derive(Debug, Clone, Default)]
pub struct HeuristicTokenizer;

impl HeuristicTokenizer {
    pub fn new() -> Self {
        HeuristicTokenizer
    }
}

impl Tokenizer for HeuristicTokenizer {
    fn count_text(&self, text: &str) -> u32 {
        // ~4 chars per token, with a small per-call floor.
        let chars = text.chars().count() as u32;
        (chars / 4).max(if text.is_empty() { 0 } else { 1 })
    }
}

/// Default output ceiling when the caller does not pin `max_tokens`.
const DEFAULT_OUTPUT_CEILING: u32 = 512;
/// Hard cap so a single unbounded request can't reserve the whole budget.
const MAX_OUTPUT_CEILING: u32 = 8192;

/// Flat input-token estimate for one image part. Images aren't tokenized
/// here, and their real cost depends on the model, the resolution and the
/// vision encoder, none of which the gateway knows ahead of the upstream. A
/// round number: large enough that a handful of images still counts, small
/// enough not to starve a single screenshot's request.
pub const IMAGE_PART_TOKENS: u32 = 1500;

/// The prompts of a request: their tokens together, the longest one's, and
/// how many there are.
#[derive(Default)]
struct Prompts {
    tokens: u32,
    longest: u32,
    count: u32,
}

impl Prompts {
    fn add(&mut self, tokens: u32) {
        self.tokens = self.tokens.saturating_add(tokens);
        self.longest = self.longest.max(tokens);
        self.count = self.count.saturating_add(1);
    }

    fn append(&mut self, more: Prompts) {
        self.tokens = self.tokens.saturating_add(more.tokens);
        self.longest = self.longest.max(more.longest);
        self.count = self.count.saturating_add(more.count);
    }
}

/// A body without a prompt in it may be this long, in bytes.
const SETTINGS_MAX: usize = 1024;

/// Where the prompts of each kind are: `messages`, or the fields of an endpoint
/// that takes a list of them. Servers name those differently, and which one a
/// server reads when a body has several is its own choice, so all count.
/// No prompt counts for more than `window`.
fn count_prompts<T: Tokenizer + ?Sized>(
    tk: &T,
    kind: RequestKind,
    body: &Value,
    window: u32,
) -> Prompts {
    let fields = |names| count_fields(names, body, window, &|item| count_item(tk, item));
    let mut prompts = match kind {
        RequestKind::Completion => fields(&["prompt"]),
        RequestKind::Reading => {
            let mut prompts = fields(&["input", "text", "input_ids"]);
            // What a vLLM plugin reads, in a shape of its own.
            let data = json_tokens(body, "data", 4);
            if data > 0 {
                prompts.add(data.min(window));
            }
            prompts
        }
        RequestKind::Pairs => count_pairs(tk, body, window),
        RequestKind::Chat | RequestKind::Other => Prompts::default(),
    };
    if prompts.count == 0 {
        let mut one = Prompts::default();
        one.add(count_prompt_tokens(tk, body, body.get("prompt")));
        one.tokens = one.tokens.saturating_add(maybe_read(tk, body));
        // Text under a name not known here is somewhere in the body, when that
        // is longer than settings are.
        if one.tokens == 0 && matches!(kind, RequestKind::Reading | RequestKind::Pairs) {
            let length = serialized_len(body);
            if length > SETTINGS_MAX {
                one.tokens = u32::try_from(length / 4).unwrap_or(u32::MAX);
            }
        }
        one.tokens = one.tokens.min(window);
        return one;
    }
    // A completion's `suffix` is read with each of its prompts.
    if let (RequestKind::Completion, Some(suffix)) = (kind, body.get("suffix")) {
        let suffix = count_item(tk, suffix);
        let each = suffix.saturating_mul(prompts.count);
        prompts.tokens = prompts.tokens.saturating_add(each);
        prompts.longest = prompts.longest.saturating_add(suffix);
    }
    // Some servers also embed or classify `messages`. They count beside the
    // list, but as no more answers.
    let beside = count_prompt_tokens(tk, body, None).min(window);
    prompts.tokens = prompts.tokens.saturating_add(beside);
    prompts.longest = prompts.longest.max(beside);
    prompts
}

/// The prompts of all the fields of a body that have one of `names`, each by
/// `count` and for no more than `most`.
fn count_fields(names: &[&str], body: &Value, most: u32, count: &dyn Fn(&Value) -> u32) -> Prompts {
    let mut prompts = Prompts::default();
    for value in names.iter().filter_map(|name| body.get(*name)) {
        if !value.is_null() {
            prompts.append(count_list(value, most, count));
        }
    }
    prompts
}

/// The prompts of a rerank or a score. A cross-encoder reads the query, and an
/// instruction where there is one, again with each document. Of two lists the
/// first of one is read with the first of the other, and so on.
fn count_pairs<T: Tokenizer + ?Sized>(tk: &T, body: &Value, window: u32) -> Prompts {
    let text = |item: &Value| count_item(tk, item);
    let with_each = ["instruction", "instruct"]
        .iter()
        .filter_map(|name| body.get(*name))
        .map(text)
        .fold(0, u32::saturating_add)
        // Printed by some chat templates and not by others.
        .saturating_add(json_tokens(body, "chat_template_kwargs", 4));
    let mut queries = count_fields(&["queries", "text_1", "data_1"], body, window, &text);
    // One query, though it may be a list: of token ids, or of content parts.
    if let Some(query) = body.get("query").filter(|query| !query.is_null()) {
        queries.add(text(query).min(window));
    }
    // What a single query and the instruction leave of the window for each
    // document. Of several queries it is not known which is read with which.
    let in_front = match queries.count {
        1 => queries.tokens.saturating_add(with_each).min(window),
        _ => with_each.min(window),
    };
    // Cohere's list of the fields of each document to read: all of them count.
    let ranked = body
        .get("rank_fields")
        .is_some_and(|fields| !fields.is_null());
    let document = |item: &Value| match ranked {
        true => text(item).saturating_add(texts_beside(tk, item)),
        false => text(item),
    };
    let names = ["documents", "items", "texts", "text_2", "data_2"];
    let documents = count_fields(&names, body, window - in_front, &document);
    let pairs = queries.count.max(documents.count);
    if pairs == 0 {
        return documents;
    }
    let several = if queries.count == 1 {
        0
    } else {
        queries.tokens
    };
    Prompts {
        tokens: in_front
            .saturating_mul(pairs)
            .saturating_add(several)
            .saturating_add(documents.tokens)
            .min(window.saturating_mul(pairs)),
        longest: queries.longest.saturating_add(documents.longest),
        count: pairs,
    }
}

/// The prompts of a `prompt` or `input` field: one string, a list of them, one
/// prompt as a list of token ids, or a list of such lists.
/// Each counts for no more than `most`.
fn count_list(value: &Value, most: u32, count: &dyn Fn(&Value) -> u32) -> Prompts {
    let mut prompts = Prompts::default();
    match value {
        Value::Array(items) => {
            let mut ids = 0u32;
            for item in items {
                match item {
                    Value::String(_) | Value::Array(_) | Value::Object(_) => {
                        prompts.add(count(item).min(most));
                    }
                    // A bare id: the list itself is the prompt.
                    _ => ids = ids.saturating_add(1),
                }
            }
            if ids > 0 {
                prompts.add(ids.min(most));
            }
        }
        one => prompts.add(count(one).min(most)),
    }
    prompts
}

/// One prompt: text, token ids at one token each, or an object with a `text`,
/// a `content` of parts or an image. An object with none of them is a document
/// of named fields, and its texts count.
/// Parsed JSON is at most 128 levels deep, so the recursion is bounded.
fn count_item<T: Tokenizer + ?Sized>(tk: &T, item: &Value) -> u32 {
    match item {
        Value::String(s) => tk.count_text(s),
        Value::Array(items) => items
            .iter()
            .map(|i| count_item(tk, i))
            .fold(0, u32::saturating_add),
        Value::Object(part) => {
            let given = |name: &&str| part.get(*name).filter(|value| !value.is_null());
            if !has_known_field(part) {
                return named_texts(tk, part, &[]);
            }
            let media = MEDIA_FIELDS.iter().filter_map(given).count();
            // Which of the two a server reads is its own choice, so both count.
            TEXT_FIELDS
                .iter()
                .filter_map(given)
                .map(|text| count_item(tk, text))
                .fold(0, u32::saturating_add)
                .saturating_add((media as u32).saturating_mul(IMAGE_PART_TOKENS))
        }
        Value::Null => 0,
        Value::Number(_) | Value::Bool(_) => 1,
    }
}

/// The fields that hold a picture, a video or a sound, or their link: a flat
/// amount each, as for an image of a chat, whatever their length.
const MEDIA_FIELDS: [&str; 8] = [
    "image_url",
    "image",
    "image_embeds",
    "video_url",
    "video",
    "audio_url",
    "audio",
    "input_audio",
];

/// The texts of a document made of named fields. Media sent in place of a link
/// to it is a flat amount.
fn named_texts<T: Tokenizer + ?Sized>(
    tk: &T,
    fields: &serde_json::Map<String, Value>,
    except: &[&str],
) -> u32 {
    let is_media = |text: &str| {
        text.split_once(',')
            .is_some_and(|(kind, _)| kind.starts_with("data:") && kind.ends_with(";base64"))
    };
    fields
        .iter()
        .filter(|(name, _)| !except.contains(&name.as_str()))
        .filter_map(|(_, value)| value.as_str())
        .map(|text| match is_media(text) {
            true => IMAGE_PART_TOKENS,
            false => tk.count_text(text),
        })
        .fold(0, u32::saturating_add)
}

/// What `count_item` leaves out of a document: the texts beside the fields it
/// knows.
fn texts_beside<T: Tokenizer + ?Sized>(tk: &T, document: &Value) -> u32 {
    match document.as_object() {
        Some(fields) if has_known_field(fields) => {
            let known = [&TEXT_FIELDS[..], &MEDIA_FIELDS[..]].concat();
            named_texts(tk, fields, &known)
        }
        _ => 0,
    }
}

/// The fields of a prompt or a document that hold its text.
const TEXT_FIELDS: [&str; 2] = ["text", "content"];

fn has_known_field(fields: &serde_json::Map<String, Value>) -> bool {
    TEXT_FIELDS
        .iter()
        .chain(&MEDIA_FIELDS)
        .any(|name| fields.get(*name).is_some_and(|value| !value.is_null()))
}

/// How many answers `name` (`n`, `best_of`) asks for, at least 1. A server
/// may read `2.0` or `"2"` as 2, so they count as that; whatever is not a
/// number of answers counts as one.
fn asked_for(body: &Value, name: &str) -> u32 {
    let asked = match body.get(name) {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().replace('_', "").parse().ok(),
        _ => None,
    };
    // The cast saturates: negative and NaN are 0, anything huge is `u32::MAX`.
    (asked.unwrap_or(1.0).ceil() as u32).max(1)
}

/// The input tokens of one prompt: message text and tool calls with a small
/// per-message overhead (or a `prompt`), plus the `tools` array and a flat cost
/// per image part. All of them matter: an agent client's tool list alone can
/// run 10-20k tokens, the files it writes are in its calls' arguments, and an
/// image part's few bytes of URL are nothing like its real cost once decoded.
fn count_prompt_tokens<T: Tokenizer + ?Sized>(tk: &T, body: &Value, prompt: Option<&Value>) -> u32 {
    let text = if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        let mut total = 0u32;
        for msg in messages {
            if let Some(content) = msg.get("content") {
                total = total.saturating_add(count_content(tk, content));
            }
            total = total.saturating_add(call_tokens(tk, msg));
            // small per-message overhead for role/formatting tokens
            total = total.saturating_add(4);
        }
        total
    } else {
        prompt.map_or(0, |prompt| count_content(tk, prompt))
    };
    // Tools are JSON schema: short, punctuation- and digit-heavy field names
    // that tokenize denser than the 4 characters a token of prose. It only
    // needs the right order of magnitude.
    text.saturating_add(json_tokens(body, "tools", 3))
        .saturating_add(image_parts(body).saturating_mul(IMAGE_PART_TOKENS))
}

/// The tool calls of a message: each one's name and arguments, and a few
/// tokens for the template's frame around them. Arguments are JSON in a string
/// and read as such, so they are not counted with its quotes escaped.
fn call_tokens<T: Tokenizer + ?Sized>(tk: &T, msg: &Value) -> u32 {
    let listed = msg.get("tool_calls").and_then(Value::as_array);
    let listed = listed.into_iter().flatten();
    listed
        .map(|call| call.get("function").unwrap_or(call))
        .chain(msg.get("function_call").filter(|call| !call.is_null()))
        .map(|call| {
            let name = call.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = match call.get("arguments") {
                Some(Value::String(s)) => tk.count_text(s),
                Some(_) => json_tokens(call, "arguments", 4),
                // A call of another shape.
                None => u32::try_from(serialized_len(call) / 4).unwrap_or(u32::MAX),
            };
            arguments
                .saturating_add(tk.count_text(name))
                .saturating_add(8)
        })
        .fold(0, u32::saturating_add)
}

/// The JSON of `field` at `chars` characters a token; nothing when it is
/// missing or `null`.
fn json_tokens(object: &Value, field: &str, chars: usize) -> u32 {
    object
        .get(field)
        .filter(|value| !value.is_null())
        .map_or(0, |value| {
            u32::try_from(serialized_len(value) / chars).unwrap_or(u32::MAX)
        })
}

/// Tokens of a chat that some chat templates print and others leave out: the
/// fields for documents and for the template itself, OpenAI's older name for
/// `tools`, and the reasoning of the turns since the last user message (what
/// is older is dropped). Reasoning under two names is the same text.
fn maybe_read<T: Tokenizer + ?Sized>(tk: &T, body: &Value) -> u32 {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return 0;
    };
    let is_user = |msg: &&Value| msg.get("role").and_then(Value::as_str) == Some("user");
    let reasoning = messages
        .iter()
        .rev()
        .take_while(|msg| !is_user(msg))
        .filter_map(|msg| {
            ["reasoning_content", "reasoning"]
                .iter()
                .filter_map(|name| Some(tk.count_text(msg.get(*name)?.as_str()?)))
                .max()
        });
    [
        json_tokens(body, "functions", 3),
        json_tokens(body, "documents", 4),
        json_tokens(body, "chat_template_kwargs", 4),
    ]
    .into_iter()
    .chain(reasoning)
    .fold(0, u32::saturating_add)
}

/// `image_url` parts across the chat messages. Servers also take one that
/// leaves its `type` out.
fn image_parts(body: &Value) -> u32 {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return 0;
    };
    let count = messages
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|part| {
            part.get("type").and_then(Value::as_str) == Some("image_url")
                || part.get("image_url").is_some()
        })
        .count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// The length `value` serializes to, counted without building the string.
fn serialized_len(value: &Value) -> usize {
    struct Counting(usize);
    impl std::io::Write for Counting {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counting = Counting(0);
    // A `Value` always serializes; the writer never fails.
    let _ = serde_json::to_writer(&mut counting, value);
    counting.0
}

/// Output tokens for `chars` characters of generated text that the upstream
/// reported no usage for, counted the way [`HeuristicTokenizer`] counts text
/// (~4 characters a token, at least 1 for any text). None is 0.
pub fn output_tokens_from_chars(chars: usize) -> u32 {
    if chars == 0 {
        return 0;
    }
    u32::try_from(chars / 4).unwrap_or(u32::MAX).max(1)
}

/// A message's content: text, or a list of parts. A part is an object with a
/// `text` (or a `refusal`, or `thinking`, which may be parts again), or, for
/// servers that take it, the text itself.
fn count_content<T: Tokenizer + ?Sized>(tk: &T, content: &Value) -> u32 {
    match content {
        Value::String(s) => tk.count_text(s),
        Value::Array(parts) => parts
            .iter()
            .map(|part| {
                let text = ["text", "refusal", "thinking"]
                    .iter()
                    .find_map(|name| part.get(*name).filter(|text| !text.is_null()));
                match (part, text) {
                    (Value::String(s), _) => tk.count_text(s),
                    (_, Some(text)) => count_content(tk, text),
                    _ => 0,
                }
            })
            .fold(0, u32::saturating_add),
        _ => 0,
    }
}

/// The most output tokens a request allows one answer, for a bill that has only
/// the answer's text to go by. Servers differ in which of several limits they
/// honour and in what they read a malformed one as, and to go by one that was
/// not honoured would bill less than was written. So it is the larger of the
/// two OpenAI names, and none at all when one of them is not a plain positive
/// number or a server's own name for it is there as well.
pub fn stated_limit(body: &Value) -> Option<u32> {
    let given = |name: &str| body.get(name).filter(|value| !value.is_null());
    if [
        "n_predict",
        "max_new_tokens",
        "max_output_tokens",
        "max_length",
    ]
    .iter()
    .any(|name| given(name).is_some())
    {
        return None;
    }
    let mut limit = None;
    for value in ["max_tokens", "max_completion_tokens"]
        .into_iter()
        .filter_map(given)
    {
        let tokens = value.as_u64().filter(|tokens| *tokens > 0)?;
        limit = limit.max(Some(u32::try_from(tokens).unwrap_or(u32::MAX)));
    }
    limit
}

/// [`stated_limit`] for all the answers a chat asks for.
pub fn chat_output_limit(body: &Value) -> Option<u32> {
    stated_limit(body).map(|each| each.saturating_mul(asked_for(body, "n")))
}

/// The output tokens to assume for one answer, and whether the request left
/// them open.
fn estimate_output_tokens(body: &Value, input_tokens: u32) -> (u32, bool) {
    // A request may carry both names for the cap. Which one a model server
    // honours is its own choice, so the reservation covers the larger.
    if let Some(max) = ["max_tokens", "max_completion_tokens"]
        .iter()
        .filter_map(|name| body.get(*name).and_then(Value::as_u64))
        .max()
    {
        // Clamp in u64 first: casting a value above u32::MAX truncates it
        // (u32::MAX + 1 would become a zero-token reservation).
        return (max.min(MAX_OUTPUT_CEILING as u64) as u32, false);
    }
    // No explicit cap: assume output proportional to input, bounded.
    (
        input_tokens.clamp(DEFAULT_OUTPUT_CEILING, MAX_OUTPUT_CEILING),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn counts_chat_messages() {
        let tk = HeuristicTokenizer::new();
        let body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": "hello world this is a test"}]
        });
        let est = tk.estimate_request(&body);
        assert!(est.input_tokens > 0);
        // no max_tokens -> default ceiling
        assert_eq!(est.estimated_output_tokens, DEFAULT_OUTPUT_CEILING);
    }

    /// A request can name its cap twice; the server chooses which it honours,
    /// so the estimate covers the larger.
    #[test]
    fn the_larger_of_two_caps_is_estimated() {
        let body = json!({"prompt": "abc", "max_tokens": 1, "max_completion_tokens": 4000});
        assert_eq!(estimate_output_tokens(&body, 1), (4000, false));
        let body = json!({"prompt": "abc", "max_tokens": 64, "max_completion_tokens": 8});
        assert_eq!(estimate_output_tokens(&body, 1), (64, false));
        let body = json!({"prompt": "abc", "max_completion_tokens": 12});
        assert_eq!(estimate_output_tokens(&body, 1), (12, false));
    }

    /// A request that names no output cap holds as much against a budget as
    /// one that names the largest: its guess of 512 let 32 requests in
    /// parallel take a 5,000-token cap to 379%. One that names a cap holds
    /// its estimate, and the per-minute estimate is the same as before.
    #[test]
    fn a_request_without_an_output_cap_holds_the_ceiling_against_a_budget() {
        let tk = HeuristicTokenizer::new();
        let open =
            tk.estimate_request(&json!({"messages": [{"role": "user", "content": "hello"}]}));
        assert!(open.open_ended);
        assert_eq!(open.total(), open.input_tokens + DEFAULT_OUTPUT_CEILING);
        assert_eq!(open.budget_hold(), open.input_tokens + MAX_OUTPUT_CEILING);
        let capped = tk.estimate_request(
            &json!({"messages": [{"role": "user", "content": "hello"}], "max_tokens": 300}),
        );
        assert!(!capped.open_ended);
        assert_eq!(capped.budget_hold(), capped.total());
        assert_eq!(capped.total(), capped.input_tokens + 300);
        // An estimate made without a request (a verdict, a search) is not open-ended.
        assert_eq!(CostEstimate::default().budget_hold(), 0);
    }

    #[test]
    fn respects_max_tokens() {
        let tk = HeuristicTokenizer::new();
        let body = json!({"prompt": "abc", "max_tokens": 16});
        let est = tk.estimate_request(&body);
        assert_eq!(est.estimated_output_tokens, 16);
    }

    #[test]
    fn caps_unbounded_output() {
        let tk = HeuristicTokenizer::new();
        let body = json!({"prompt": "x", "max_tokens": 999999});
        let est = tk.estimate_request(&body);
        assert_eq!(est.estimated_output_tokens, MAX_OUTPUT_CEILING);
    }

    #[test]
    fn tools_count_at_three_characters_a_token() {
        let tk = HeuristicTokenizer::new();
        let plain = json!({"messages": [{"role": "user", "content": "hi"}]});
        let mut with_tools = plain.clone();
        with_tools["tools"] = json!([{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}]);
        let tools_len = with_tools["tools"].to_string().len() as u32;
        assert_eq!(
            tk.estimate_request(&with_tools).input_tokens,
            tk.estimate_request(&plain).input_tokens + tools_len / 3
        );
    }

    #[test]
    fn each_image_part_counts_a_flat_amount() {
        let tk = HeuristicTokenizer::new();
        let body = json!({"messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "what is this"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
            ]},
            {"role": "assistant", "content": "it's a cat"},
            {"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "https://example.com/x.png"}}
            ]}
        ]});
        let text_only = tk.count_text("what is this") + tk.count_text("it's a cat") + 3 * 4;
        assert_eq!(
            tk.estimate_request(&body).input_tokens,
            text_only + 2 * IMAGE_PART_TOKENS
        );
    }

    #[test]
    fn the_tools_length_is_counted_not_built() {
        let tools = json!([{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}]);
        assert_eq!(serialized_len(&tools), tools.to_string().len());
    }

    #[test]
    fn output_from_characters_matches_the_text_count() {
        assert_eq!(output_tokens_from_chars(0), 0);
        assert_eq!(output_tokens_from_chars(3), 1);
        assert_eq!(output_tokens_from_chars(400), 100);
        let text = "x".repeat(400);
        assert_eq!(
            output_tokens_from_chars(400),
            HeuristicTokenizer::new().count_text(&text)
        );
    }

    #[test]
    fn max_tokens_above_u32_clamps_instead_of_wrapping() {
        let tk = HeuristicTokenizer::new();
        // u32::MAX + 1 truncates to 0 if cast before clamping.
        let body = json!({"prompt": "x", "max_tokens": u32::MAX as u64 + 1});
        let est = tk.estimate_request(&body);
        assert_eq!(est.estimated_output_tokens, MAX_OUTPUT_CEILING);
    }

    fn estimate(kind: RequestKind, body: Value) -> CostEstimate {
        HeuristicTokenizer::new().estimate(kind, &body)
    }

    /// (input, longest prompt, output, open-ended)
    fn parts(est: CostEstimate) -> (u32, u32, u32, bool) {
        (
            est.input_tokens,
            est.longest_prompt,
            est.estimated_output_tokens,
            est.open_ended,
        )
    }

    #[test]
    fn answers_multiply_the_output_and_not_the_input() {
        let chat = |n: u32, max: u32| {
            let messages = json!([{"role": "user", "content": "abcdabcd"}]);
            let body = json!({"messages": messages, "max_tokens": max, "n": n, "best_of": 50});
            parts(estimate(RequestKind::Chat, body))
        };
        assert_eq!(chat(1, 300), (6, 6, 300, false));
        // `best_of` is a field of completions only.
        assert_eq!(chat(100, 300), (6, 6, 30_000, false));
        // The ceiling is each answer's.
        assert_eq!(chat(3, 1_000_000), (6, 6, 3 * MAX_OUTPUT_CEILING, false));

        let completion = |body| parts(estimate(RequestKind::Completion, body));
        for (n, best_of) in [(2, 5), (5, 2)] {
            let body = json!({"prompt": "abcd", "max_tokens": 10, "n": n, "best_of": best_of});
            assert_eq!(completion(body), (1, 1, 50, false));
        }
    }

    /// The hold and the guess of a request without an output cap are for each
    /// answer. The guess goes by the length of a prompt, not of the list.
    #[test]
    fn an_open_ended_request_holds_the_ceiling_for_each_answer() {
        let body = json!({"messages": [{"role": "user", "content": "hello"}], "n": 4});
        let est = estimate(RequestKind::Chat, body);
        assert_eq!(parts(est), (5, 5, 4 * DEFAULT_OUTPUT_CEILING, true));
        assert_eq!(est.budget_hold(), 5 + 4 * MAX_OUTPUT_CEILING);
        let prompt = "abcd".repeat(1000);
        let est = estimate(
            RequestKind::Completion,
            json!({"prompt": [prompt, prompt, "x"], "n": 2}),
        );
        assert_eq!(parts(est), (2001, 1000, 6 * 1000, true));
        assert_eq!(est.budget_hold(), 2001 + 6 * MAX_OUTPUT_CEILING);
    }

    /// No value of `n` panics, wraps, or makes a request cheaper than one
    /// answer, and what a lenient server reads as a number counts as it.
    #[test]
    fn odd_answer_counts_never_make_a_request_cheaper() {
        let output = |kind, n: &Value| {
            let est = estimate(kind, json!({"prompt": "abcd", "max_tokens": 300, "n": n}));
            assert!(est.total() >= 301 && est.budget_hold() >= 301, "{n}");
            est.estimated_output_tokens
        };
        let one = [
            json!(null),
            json!(0),
            json!(-1),
            json!(i64::MIN),
            json!(-2.5),
            json!(0.1),
            json!("-3"),
            json!("nan"),
            json!("many"),
            json!(""),
            json!(true),
            json!([100]),
            json!({"n": 100}),
        ];
        let more = [
            (json!(2.0), 600),
            (json!(1.5), 600),
            (json!("2"), 600),
            (json!(" 1_00 "), 30_000),
            (json!(1u64 << 32), u32::MAX),
            (json!(u64::MAX), u32::MAX),
            (json!(1e300), u32::MAX),
            (json!("1e999"), u32::MAX),
        ];
        for kind in [RequestKind::Chat, RequestKind::Completion] {
            for n in &one {
                assert_eq!(output(kind, n), 300, "{n}");
            }
            for (n, tokens) in &more {
                assert_eq!(output(kind, n), *tokens, "{n}");
            }
        }
        // Held open-ended, and with a list of prompts on top.
        let est = estimate(
            RequestKind::Completion,
            json!({"prompt": ["a", "b", "c"], "n": u64::MAX}),
        );
        assert_eq!((est.total(), est.budget_hold()), (u32::MAX, u32::MAX));
    }

    /// Every shape OpenAI's `prompt` and `input` take, and some they do not.
    #[test]
    fn every_shape_of_a_list_of_prompts_is_counted() {
        let k = "abcd".repeat(1000);
        // (the field, tokens, the longest prompt, how many prompts)
        let shapes = [
            (json!(k), 1000, 1000, 1),
            (json!([k]), 1000, 1000, 1),
            (json!(vec![k.clone(); 50]), 50_000, 1000, 50),
            (json!([k, "abcd"]), 1001, 1000, 2),
            (json!(vec![7; 1000]), 1000, 1000, 1),
            (json!([vec![7; 1000], vec![7; 10]]), 1010, 1000, 2),
            (json!([{"text": k}, {"text": "abcd"}]), 1001, 1000, 2),
            // Read as ids by a lenient server.
            (json!([true, 1.0, null]), 3, 3, 1),
            (json!([["abcd", {"text": "abcd"}, [1, 2]]]), 4, 4, 1),
            (json!([]), 0, 0, 1),
            (json!(""), 0, 0, 1),
            (json!([""]), 0, 0, 1),
            (json!({}), 0, 0, 1),
        ];
        for (value, tokens, longest, count) in shapes {
            let completion = estimate(
                RequestKind::Completion,
                json!({"prompt": value, "max_tokens": 10}),
            );
            assert_eq!(
                parts(completion),
                (tokens, longest, 10 * count, false),
                "{value}"
            );
            // An embedding has no output, whatever the body asks for.
            let embedding = estimate(
                RequestKind::Reading,
                json!({"input": value, "max_tokens": 10, "n": 9}),
            );
            assert_eq!(parts(embedding), (tokens, longest, 0, false), "{value}");
            assert_eq!(embedding.budget_hold(), tokens);
        }
        // A server that embeds a conversation, and a body that has both.
        let messages = json!([{"role": "user", "content": k}]);
        let est = estimate(RequestKind::Reading, json!({"messages": messages}));
        assert_eq!(parts(est), (1004, 1004, 0, false));
        for (kind, field) in [
            (RequestKind::Reading, "input"),
            (RequestKind::Completion, "prompt"),
        ] {
            let mut body = json!({"messages": [], "max_tokens": 1});
            body[field] = json!(k);
            assert_eq!(estimate(kind, body).input_tokens, 1000, "{field}");
        }
    }

    /// A content part may be the text itself.
    #[test]
    fn a_content_part_that_is_a_string_counts() {
        let content = json!(["abcdabcd", {"type": "text", "text": "abcd"}, 5, null]);
        let est = estimate(
            RequestKind::Chat,
            json!({"messages": [{"role": "user", "content": content}]}),
        );
        assert_eq!(est.input_tokens, 3 + 4);
    }

    /// The limit a bill may stop at is only one that is beyond doubt: the
    /// larger of the two names, and none where a server may read another.
    #[test]
    fn a_limit_is_stated_only_beyond_doubt() {
        for (body, limit) in [
            (json!({}), None),
            (json!({"max_tokens": 64}), Some(64)),
            (
                json!({"max_completion_tokens": 64, "max_tokens": null}),
                Some(64),
            ),
            (
                json!({"max_tokens": 64, "max_completion_tokens": 100_000}),
                Some(100_000),
            ),
            (json!({"max_tokens": u64::MAX}), Some(u32::MAX)),
            // Some servers read these as numbers, and 0 or -1 as no limit.
            (
                json!({"max_tokens": 64, "max_completion_tokens": "9000"}),
                None,
            ),
            (
                json!({"max_tokens": 64, "max_completion_tokens": 9000.0}),
                None,
            ),
            (json!({"max_tokens": 0}), None),
            (json!({"max_tokens": -1}), None),
            // llama.cpp goes by its own name before OpenAI's.
            (json!({"max_tokens": 1, "n_predict": 9000}), None),
            (json!({"max_tokens": 1, "max_new_tokens": 9000}), None),
        ] {
            assert_eq!(stated_limit(&body), limit, "{body}");
        }
        // For all the answers together, past the ceiling of the estimate.
        let body = json!({"messages": [], "max_tokens": 9_000, "n": 3});
        assert_eq!(chat_output_limit(&body), Some(27_000));
        let est = estimate(RequestKind::Chat, body);
        assert_eq!(est.output_limit, Some(27_000));
        assert_eq!(est.estimated_output_tokens, 3 * MAX_OUTPUT_CEILING);
        let list = json!({"prompt": ["a", "b"], "max_tokens": 10, "best_of": 2});
        assert_eq!(
            estimate(RequestKind::Completion, list).output_limit,
            Some(40)
        );
    }

    /// A reranker reads the query again with each document, whatever its
    /// server calls the fields.
    #[test]
    fn a_query_counts_with_each_of_its_documents() {
        let words = |tokens: usize| "abcd".repeat(tokens);
        let (query, documents) = (words(10), vec![words(100), words(50), words(1)]);
        let together = (151 + 3 * 10, 110, 0, false);
        for body in [
            json!({"query": query, "documents": documents}),
            json!({"query": query, "texts": documents}),
            json!({"query": query, "items": documents}),
            json!({"text_1": query, "text_2": documents}),
            json!({"data_1": [query], "data_2": documents}),
            json!({"queries": query, "documents": documents}),
            json!({"query": vec![7; 10], "items": [vec![7; 100], vec![7; 50], vec![7]]}),
            json!({"query": [{"type": "text", "text": query}], "documents": documents}),
            json!({"query": query, "documents":
                [{"text": documents[0]}, {"title": words(20), "body": words(30)}, documents[2]]}),
            json!({"query": {"content": [{"type": "text", "text": query}]},
                   "documents": documents, "max_tokens": 5}),
        ] {
            let est = estimate(RequestKind::Pairs, body.clone());
            assert_eq!(parts(est), together, "{body}");
            assert_eq!(est.budget_hold(), 181, "{body}");
        }
        // One document, as text or in a list.
        for documents in [json!(words(100)), json!([words(100)])] {
            let est = estimate(
                RequestKind::Pairs,
                json!({"query": query, "documents": documents}),
            );
            assert_eq!(est.input_tokens, 110);
        }
        // Two lists are read side by side.
        let lists = json!({"text_1": [words(5), words(6)], "text_2": [words(7), words(8)]});
        assert_eq!(
            parts(estimate(RequestKind::Pairs, lists)),
            (26, 14, 0, false)
        );
        // What goes in front of each pair.
        for beside in [
            json!({"instruction": words(200)}),
            json!({"instruct": words(200)}),
            json!({"chat_template_kwargs": {"instruction": words(200)}}),
        ] {
            let mut body = beside;
            body["query"] = json!(query);
            body["documents"] = json!(documents);
            let input = estimate(RequestKind::Pairs, body).input_tokens;
            assert!((781..800).contains(&input), "{input}");
        }
        // An image costs what it does in a chat, not its address or bytes.
        let image = json!({"type": "image_url", "image_url": {"url": words(9_000)}});
        let body =
            json!({"query": query, "documents": [{"content": [image]}, {"image": words(9)}]});
        let input = estimate(RequestKind::Pairs, body).input_tokens;
        assert_eq!(input, 20 + 2 * IMAGE_PART_TOKENS);
        // Text beside an empty field, in the fields to rank by, or that only
        // looks like media.
        let content = json!([{"type": "text", "text": words(100)}]);
        for (beside, document) in [
            (json!({}), json!({"text": null, "content": content})),
            (json!({}), json!({"text": "", "content": content})),
            (
                json!({"rank_fields": ["body"]}),
                json!({"text": "", "body": words(100)}),
            ),
            (json!({}), json!({"body": format!("data: {}", words(98))})),
        ] {
            let mut body = beside;
            body["query"] = json!(query);
            body["documents"] = json!([document]);
            let input = estimate(RequestKind::Pairs, body).input_tokens;
            assert!((109..112).contains(&input), "{input}: {document:.60}");
        }
        // Media is a flat amount each, by whatever name.
        for part in [
            json!({"type": "video_url", "video_url": {"url": "https://example.com/a.mp4"}}),
            json!({"type": "image_embeds", "image_embeds": words(9_000)}),
        ] {
            let body = json!({"query": query, "documents": [{"content": [part]}]});
            let input = estimate(RequestKind::Pairs, body).input_tokens;
            assert_eq!(input, 10 + IMAGE_PART_TOKENS);
        }
        let inline = format!("data:image/png;base64,{}", words(9_000));
        let body = json!({"query": query, "documents": [{"picture": inline}]});
        let input = estimate(RequestKind::Pairs, body).input_tokens;
        assert_eq!(input, 10 + IMAGE_PART_TOKENS);
        // The fields to rank by count once, known or not.
        for (document, tokens) in [
            (json!({"Title": words(10), "Content": words(90)}), 100),
            (json!({"text": words(10), "content": words(90)}), 100),
            (json!({"text": words(10), "body": words(90)}), 100),
        ] {
            let body = json!({"query": query, "documents": [document], "rank_fields": ["a", "b"]});
            let input = estimate(RequestKind::Pairs, body).input_tokens;
            assert_eq!(input, 10 + tokens);
        }
    }

    /// Text a request sends under a name nobody here knows still counts.
    #[test]
    fn unknown_fields_of_a_request_that_is_only_read_count() {
        let k = "abcd".repeat(1000);
        for (kind, body) in [
            (RequestKind::Reading, json!({"data": {"text": k}})),
            (
                RequestKind::Reading,
                json!({"input": "a", "data": {"text": k}}),
            ),
            (RequestKind::Reading, json!({"passages": [k]})),
            (RequestKind::Pairs, json!({"passages": [k]})),
        ] {
            let input = estimate(kind, body.clone()).input_tokens;
            assert!((1000..1010).contains(&input), "{input}: {body:.60}");
        }
    }

    /// A server that cuts prompts to the window cuts each on its own: short
    /// ones leave no room for a long one.
    #[test]
    fn no_prompt_counts_past_a_window() {
        let tk = HeuristicTokenizer::new();
        let words = |tokens: usize| "abcd".repeat(tokens);
        let mut texts = vec![words(10); 19];
        texts.push(words(20_000));
        let long = json!({"query": words(30), "texts": vec![words(4_000); 20]});
        let mixed = json!({"query": words(5), "texts": texts});
        let query = json!({"query": words(900), "texts": ["abcd", "abcd"], "instruct": "abcd"});
        let lists = json!({"text_1": [words(500), "abcd"], "text_2": [words(500), "abcd"]});
        for (kind, body, whole, within) in [
            (RequestKind::Pairs, long, 80_600, 20 * 512),
            (RequestKind::Pairs, mixed, 20_290, 19 * 15 + 512),
            (RequestKind::Pairs, query, 1_804, 2 * 512),
            (RequestKind::Pairs, lists, 1_002, 1_002),
            (
                RequestKind::Reading,
                json!({"input": texts}),
                20_190,
                190 + 512,
            ),
            (
                RequestKind::Reading,
                json!({"input": vec![7; 900]}),
                900,
                512,
            ),
            (
                RequestKind::Reading,
                json!({"input_ids": [vec![7; 900], vec![7; 9]]}),
                909,
                521,
            ),
            (
                RequestKind::Reading,
                json!({"data": {"text": words(900)}}),
                902,
                512,
            ),
        ] {
            assert_eq!(tk.estimate(kind, &body).input_tokens, whole, "{body:.60}");
            assert_eq!(tk.input_within(kind, &body, 512), within, "{body:.60}");
            assert_eq!(tk.input_within(kind, &body, 100_000), whole, "{body:.60}");
        }
    }

    /// Moderation, classification and pooling read as embeddings do.
    #[test]
    fn what_is_read_without_an_answer_counts_as_input() {
        let k = "abcd".repeat(1000);
        let image = json!({"type": "image_url", "image_url": {"url": k}});
        for (body, input) in [
            (json!({"input": k}), 1000),
            (json!({"input": [k, k]}), 2000),
            (json!({"text": [k, k]}), 2000),
            (json!({"input": [{"type": "text", "text": k}, image]}), 2500),
            (json!({"messages": [{"role": "user", "content": k}]}), 1004),
            (
                json!({"input": null, "messages": [{"role": "user", "content": k}]}),
                1004,
            ),
        ] {
            let est = estimate(RequestKind::Reading, body.clone());
            assert_eq!(
                (est.input_tokens, est.estimated_output_tokens),
                (input, 0),
                "{body:.60}"
            );
        }
    }

    /// Images, speech and the rest: `n` is pictures and `input` is
    /// not counted, so the estimate stays what it always was, and with it what
    /// such a request is billed when its server reports no usage.
    #[test]
    fn other_kinds_do_not_count_n_or_input() {
        let long = "abcd".repeat(40_000);
        for (body, input) in [
            (json!({"prompt": "abcdabcd", "n": 10}), 2),
            (json!({"prompt": "abcdabcd", "n": "10"}), 2),
            (json!({"input": long, "voice": "a"}), 0),
            (json!({"input": [long, long]}), 0),
            (json!({"query": "q", "documents": [long]}), 0),
        ] {
            let est = estimate(RequestKind::Other, body);
            assert_eq!(parts(est), (input, input, DEFAULT_OUTPUT_CEILING, true));
            assert_eq!(est.budget_hold(), input + MAX_OUTPUT_CEILING);
        }
    }

    /// What a chat template prints besides the messages' text counts too: the
    /// calls an agent made, what it thought in the turn it is in, and the
    /// fields beside the messages. No window is compared with what only some
    /// templates print. A `null` is nothing.
    #[test]
    fn all_a_chat_template_prints_counts() {
        let k = "abcd".repeat(1000);
        let chat = |assistant: Value, beside: Value| {
            let mut body = beside;
            body["messages"] = json!([
                {"role": "user", "content": "abcd"}, assistant, {"role": "tool", "content": "abcd"},
            ]);
            let est = estimate(RequestKind::Chat, body);
            (est.input_tokens, est.longest_prompt)
        };
        let nothing = chat(json!({"role": "assistant", "content": null}), json!({}));
        assert_eq!(nothing, (2 + 3 * 4, 2 + 3 * 4));
        let nulls = json!({"tool_calls": null, "function_call": null, "reasoning": null});
        assert_eq!(chat(nulls, json!({"documents": null})), nothing);
        let counts = |assistant: Value, beside: Value| {
            let what = format!("{assistant:.60} {beside:.60}");
            let (input, longest) = chat(assistant, beside);
            assert!(
                (1000..1400).contains(&(input - nothing.0)),
                "{what}: {input}"
            );
            longest - nothing.1 > 0
        };
        let call = json!({"name": "write", "arguments": k});
        for sure in [
            json!({"tool_calls": [{"id": "a", "type": "function", "function": call}]}),
            json!({"function_call": call}),
            json!({"tool_calls": [{"function": {"name": "write", "arguments": {"text": k}}}]}),
            json!({"tool_calls": [{"type": "custom", "custom": {"name": "write", "input": k}}]}),
            json!({"content": [{"type": "refusal", "refusal": k}]}),
            json!({"content": [{"type": "thinking", "thinking": [{"type": "text", "text": k}]}]}),
        ] {
            assert!(counts(sure, json!({})));
        }
        for beside in [
            json!({"functions": [{"name": "f", "description": k}]}),
            json!({"documents": [{"title": "t", "text": k}]}),
            json!({"chat_template_kwargs": {"model_identity": k}}),
        ] {
            assert!(!counts(json!({}), beside));
        }
        assert!(!counts(json!({"reasoning_content": k}), json!({})));
        assert!(!counts(
            json!({"reasoning_content": k, "reasoning": k}),
            json!({})
        ));
        // Thoughts older than the last user message are dropped.
        let messages = json!([
            {"role": "assistant", "content": "abcd", "reasoning_content": k},
            {"role": "user", "content": "abcd"},
        ]);
        let est = estimate(RequestKind::Chat, json!({"messages": messages}));
        assert_eq!(est.input_tokens, 2 + 2 * 4);
        // An image part without its `type`.
        let content = json!([{"image_url": {"url": "data:,"}}]);
        let body = json!({"messages": [{"role": "user", "content": content}]});
        let est = estimate(RequestKind::Chat, body);
        assert_eq!(est.input_tokens, IMAGE_PART_TOKENS + 4);
    }

    #[test]
    fn a_suffix_is_read_with_each_prompt() {
        let k = "abcd".repeat(1000);
        let body = json!({"prompt": ["abcd", "abcdabcd"], "suffix": k, "max_tokens": 1});
        let est = estimate(RequestKind::Completion, body);
        assert_eq!(parts(est), (2003, 1002, 2, false));
        let input = json!([{"content": [{"type": "text", "text": k}]}]);
        let est = estimate(RequestKind::Reading, json!({"input": input}));
        assert_eq!(parts(est), (1000, 1000, 0, false));
    }
}
