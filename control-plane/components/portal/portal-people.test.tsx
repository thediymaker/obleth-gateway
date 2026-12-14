// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { PortalPeople, type PortalPerson } from "./portal-people";
import { addPortalMember, removePortalMember } from "@/app/actions/portal";

vi.mock("next/navigation", () => ({ useRouter: () => ({ refresh: vi.fn() }) }));
vi.mock("@/app/actions/portal", () => ({
  addPortalMember: vi.fn(async () => ({ ok: true })),
  changePortalMember: vi.fn(async () => ({ ok: true })),
  removePortalMember: vi.fn(async () => ({ ok: true })),
}));

const person = (email: string, level: PortalPerson["level"]): PortalPerson => ({ key: email, email, level, changeable: true });

let root: Root;
let host: HTMLDivElement;
const rowOf = (email: string) => [...document.querySelectorAll<HTMLElement>("tbody tr")].find((tr) => tr.textContent?.includes(email))!;
const takeOut = (email: string) => [...rowOf(email).querySelectorAll<HTMLButtonElement>("button")].find((b) => b.textContent?.trim() === "Take out…")!;
const render = (people: PortalPerson[]) =>
  act(async () => root.render(<PortalPeople tenantId="t1" tenantName="class" me="bo@example.edu" people={people} />));

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.mocked(addPortalMember).mockClear();
  vi.mocked(removePortalMember).mockClear();
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
});

afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
});

it("does not offer the only manager a way out, and does once there is another", async () => {
  await render([person("bo@example.edu", "manager"), person("ana@example.edu", "member")]);
  expect(rowOf("bo@example.edu").textContent).toContain("the only one");
  expect(takeOut("bo@example.edu").disabled).toBe(true);
  expect(takeOut("ana@example.edu").disabled).toBe(false);

  await render([person("bo@example.edu", "manager"), person("ana@example.edu", "manager")]);
  expect(rowOf("bo@example.edu").textContent).not.toContain("the only one");
  expect(takeOut("bo@example.edu").disabled).toBe(false);
});

it("names the tenant the page showed when it adds or takes out someone", async () => {
  await render([person("bo@example.edu", "manager"), person("ana@example.edu", "member")]);
  const email = document.querySelector<HTMLInputElement>('form[aria-label="Add someone"] input[type="email"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(email, "New@Example.edu");
    email.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => { email.form!.requestSubmit(); });
  expect(vi.mocked(addPortalMember).mock.calls).toEqual([[{ tenantId: "t1", email: "New@Example.edu", role: "member" }]]);

  await act(async () => takeOut("ana@example.edu").click());
  const confirm = [...document.querySelectorAll<HTMLButtonElement>('[role="dialog"] button, [role="alertdialog"] button')].find((b) => b.textContent?.trim() === "Take out")!;
  await act(async () => confirm.click());
  expect(vi.mocked(removePortalMember).mock.calls).toEqual([["t1", "ana@example.edu"]]);
});
