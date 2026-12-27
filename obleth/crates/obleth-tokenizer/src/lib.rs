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
    /// An `input` or a list of them, and no output tokens.
    Embedding,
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

    /// Estimate cost from a parsed body of the given kind.
    fn estimate(&self, kind: RequestKind, body: &Value) -> CostEstimate {
        let prompts = count_prompts(self, kind, body);
        let answers = match kind {
            RequestKind::Chat => asked_for(body, "n"),
            RequestKind::Completion => asked_for(body, "n")
                .max(asked_for(body, "best_of"))
                .saturating_mul(prompts.count.max(1)),
            RequestKind::Embedding | RequestKind::Other => 1,
        };
        let (each, open_ended) = match kind {
            RequestKind::Embedding => (0, false),
            _ => estimate_output_tokens(body, prompts.longest),
        };
        CostEstimate {
            input_tokens: prompts.tokens,
            estimated_output_tokens: each.saturating_mul(answers),
            open_ended,
            longest_prompt: prompts.longest,
            answers,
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
}

/// Where the prompts of each kind are: `messages`, or the `prompt` or `input`
/// of an endpoint that takes a list of them.
fn count_prompts<T: Tokenizer + ?Sized>(tk: &T, kind: RequestKind, body: &Value) -> Prompts {
    let list = match kind {
        RequestKind::Completion => body.get("prompt"),
        RequestKind::Embedding => body.get("input"),
        RequestKind::Chat | RequestKind::Other => None,
    };
    let Some(list) = list else {
        let mut one = Prompts::default();
        one.add(count_prompt_tokens(tk, body, body.get("prompt")));
        one.tokens = one.tokens.saturating_add(maybe_read(tk, body));
        return one;
    };
    let mut prompts = count_list(tk, list);
    // A completion's `suffix` is read with each of its prompts.
    if let (RequestKind::Completion, Some(suffix)) = (kind, body.get("suffix")) {
        let suffix = count_item(tk, suffix);
        let each = suffix.saturating_mul(prompts.count);
        prompts.tokens = prompts.tokens.saturating_add(each);
        prompts.longest = prompts.longest.saturating_add(suffix);
    }
    // Some servers also embed `messages`. Which field a server reads when a
    // body has both is its own choice, so both count, but as no more answers.
    let beside = count_prompt_tokens(tk, body, None);
    prompts.tokens = prompts.tokens.saturating_add(beside);
    prompts.longest = prompts.longest.max(beside);
    prompts
}

/// The prompts of a `prompt` or `input` field: one string, a list of them, one
/// prompt as a list of token ids, or a list of such lists.
fn count_list<T: Tokenizer + ?Sized>(tk: &T, value: &Value) -> Prompts {
    let mut prompts = Prompts::default();
    match value {
        Value::Array(items) => {
            let mut ids = 0u32;
            for item in items {
                match item {
                    Value::String(_) | Value::Array(_) | Value::Object(_) => {
                        prompts.add(count_item(tk, item));
                    }
                    // A bare id: the list itself is the prompt.
                    _ => ids = ids.saturating_add(1),
                }
            }
            if ids > 0 {
                prompts.add(ids);
            }
        }
        one => prompts.add(count_item(tk, one)),
    }
    prompts
}

/// One prompt: text, token ids at one token each, or an object with a `text`
/// or a `content` of parts.
/// Parsed JSON is at most 128 levels deep, so the recursion is bounded.
fn count_item<T: Tokenizer + ?Sized>(tk: &T, item: &Value) -> u32 {
    match item {
        Value::String(s) => tk.count_text(s),
        Value::Array(items) => items
            .iter()
            .map(|i| count_item(tk, i))
            .fold(0, u32::saturating_add),
        Value::Object(part) => ["text", "content"]
            .iter()
            .find_map(|name| part.get(*name))
            .map_or(0, |text| count_item(tk, text)),
        Value::Null => 0,
        Value::Number(_) | Value::Bool(_) => 1,
    }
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
                RequestKind::Embedding,
                json!({"input": value, "max_tokens": 10, "n": 9}),
            );
            assert_eq!(parts(embedding), (tokens, longest, 0, false), "{value}");
            assert_eq!(embedding.budget_hold(), tokens);
        }
        // A server that embeds a conversation, and a body that has both.
        let messages = json!([{"role": "user", "content": k}]);
        let est = estimate(RequestKind::Embedding, json!({"messages": messages}));
        assert_eq!(parts(est), (1004, 1004, 0, false));
        for (kind, field) in [
            (RequestKind::Embedding, "input"),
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

    /// Images, speech, moderation and the rest: `n` is pictures and `input` is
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
        let est = estimate(RequestKind::Embedding, json!({"input": input}));
        assert_eq!(parts(est), (1000, 1000, 0, false));
    }
}
