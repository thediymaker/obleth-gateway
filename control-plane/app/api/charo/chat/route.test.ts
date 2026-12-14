import { beforeEach, expect, it, vi } from "vitest";
import { NextRequest } from "next/server";
const mocks = vi.hoisted(() => ({ guard: vi.fn(), chat: vi.fn(), images: vi.fn(), usageLogs: vi.fn(async (_params: { includeInternal?: boolean }) => [] as unknown[]) }));
vi.mock("@/lib/auth/guard", () => ({ guardAdmin: mocks.guard }));
vi.mock("@/lib/charo/gateway", () => ({ gatewayChat: mocks.chat, gatewayImages: mocks.images }));
vi.mock("@/lib/obleth", () => ({ obleth: { listModels: async () => [], getRequestSpans: async () => [], usageLogs: mocks.usageLogs } }));
import { POST } from "./route";
const request = (body: unknown) => new NextRequest("http://localhost/api/charo/chat", { method: "POST", body: JSON.stringify(body) });
beforeEach(() => { vi.clearAllMocks(); mocks.guard.mockResolvedValue(null); });
it("denies unauthorized callers before using the system key", async () => {
  mocks.guard.mockResolvedValue(new Response("unauthorized", { status: 401 }));
  expect((await POST(request({}))).status).toBe(401); expect(mocks.chat).not.toHaveBeenCalled();
});
it("validates input before invoking inference", async () => {
  expect((await POST(request({ model: "m", messages: [{ role: "user", content: "hi" }], generation: { maxTokens: -2 } }))).status).toBe(400);
  expect(mocks.chat).not.toHaveBeenCalled();
});
it("passes comparison parameters without the assistant persona and returns measured usage", async () => {
  mocks.chat.mockResolvedValue(new Response('data: {"choices":[{"delta":{"content":"answer"}}]}\r\n\r\ndata: {"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":4}}\r\n\r\ndata: [DONE]\r\n\r\n', { headers: { "Content-Type": "text/event-stream", "x-obleth-request-id": "request-1" } }));
  const response = await POST(request({ model: "m", bare: true, messages: [{ role: "user", content: "hi" }], generation: { systemPrompt: "Be brief", temperature: 0.2, maxTokens: 50 } }));
  const text = await response.text();
  expect(mocks.chat.mock.calls[0][0]).toMatchObject({ messages: [{ role: "system", content: "Be brief" }, { role: "user", content: "hi" }], temperature: 0.2, max_tokens: 50 });
  expect(text).toContain('"outputTokens":4'); expect(text).toContain('"requestId":"request-1"'); expect(text).toContain('"text":"answer"');
});
it("relays a model's thinking as its own event, from either reasoning field, and times the first token of either kind", async () => {
  mocks.chat.mockResolvedValue(new Response(
    'data: {"choices":[{"delta":{"reasoning":"391 = 17 × 23"}}]}\n\n' +
    'data: {"choices":[{"delta":{"reasoning_content":", so"}}]}\n\n' +
    'data: {"choices":[{"delta":{"content":"No."}}]}\n\ndata: [DONE]\n\n',
    { headers: { "Content-Type": "text/event-stream" } },
  ));
  const text = await (await POST(request({ model: "m", bare: true, messages: [{ role: "user", content: "Is 391 prime?" }] }))).text();
  expect(text).toContain('event: reasoning\ndata: {"text":"391 = 17 × 23"}');
  expect(text).toContain('event: reasoning\ndata: {"text":", so"}');
  expect(text).toContain('event: token\ndata: {"text":"No."}');
  expect(text.indexOf("event: reasoning")).toBeLessThan(text.indexOf("event: token"));
  expect(text).toMatch(/"ttftMs":\d/);
});
it("relays the thinking of a buffered (non-streaming) completion", async () => {
  mocks.chat.mockResolvedValue(new Response(JSON.stringify({ choices: [{ message: { content: "No.", reasoning: "It factors." } }] }), { headers: { "Content-Type": "application/json" } }));
  const text = await (await POST(request({ model: "m", bare: true, messages: [{ role: "user", content: "Is 391 prime?" }] }))).text();
  expect(text).toContain('event: reasoning\ndata: {"text":"It factors."}');
  expect(text).toContain('event: token\ndata: {"text":"No."}');
});
it("streams each token as it arrives from a CRLF-framed upstream, before the upstream closes", async () => {
  const enc = new TextEncoder();
  let finish!: () => void;
  const upstream = new ReadableStream<Uint8Array>({
    start(c) {
      c.enqueue(enc.encode('data: {"choices":[{"delta":{"content":"first"}}]}\r\n\r\n'));
      finish = () => { c.enqueue(enc.encode("data: [DONE]\r\n\r\n")); c.close(); };
    },
  });
  mocks.chat.mockResolvedValue(new Response(upstream, { headers: { "Content-Type": "text/event-stream" } }));
  const res = await POST(request({ model: "m", bare: true, messages: [{ role: "user", content: "hi" }] }));
  const reader = res.body!.getReader();
  const dec = new TextDecoder();
  let seen = "";
  while (!seen.includes('"text":"first"')) seen += dec.decode((await reader.read()).value);
  finish();
  while (true) { const { value, done } = await reader.read(); if (done) break; seen += dec.decode(value); }
  expect(seen).toContain("event: done");
});
it("says which model auto chose and how it read the request, as the reply starts", async () => {
  mocks.chat.mockResolvedValue(new Response('data: {"choices":[{"delta":{"content":"answer"}}]}\n\ndata: [DONE]\n\n', { headers: {
    "Content-Type": "text/event-stream", "x-obleth-request-id": "request-2",
    "x-obleth-auto-model": "beta", "x-obleth-auto-why": "topics=coding; difficulty=2; from=classifier; candidates=3",
  } }));
  const text = await (await POST(request({ model: "auto", bare: true, messages: [{ role: "user", content: "hi" }] }))).text();
  expect(text).toContain('event: request\ndata: {"requestId":"request-2","route":{"model":"beta","why":"topics=coding; difficulty=2; from=classifier; candidates=3"}}');
  expect(text.indexOf("event: request")).toBeLessThan(text.indexOf("event: token"));
});
it("finds the answer's receipt among internal traffic, where the dashboard's own requests are recorded", async () => {
  mocks.usageLogs.mockImplementation(async (params) => params.includeInternal ? [{ model: "beta", cost_usd: 0.0042, status_code: 200 }] : []);
  mocks.chat.mockResolvedValue(new Response('data: {"choices":[{"delta":{"content":"answer"}}]}\n\ndata: [DONE]\n\n', { headers: { "Content-Type": "text/event-stream", "x-obleth-request-id": "request-3" } }));
  const text = await (await POST(request({ model: "auto", bare: true, messages: [{ role: "user", content: "hi" }] }))).text();
  expect(text).toContain('"costUsd":0.0042');
  expect(text).toContain('"model":"beta"');
  expect(text).toContain('"traced":false');
});
