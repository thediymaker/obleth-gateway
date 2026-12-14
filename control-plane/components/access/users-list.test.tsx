// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { assignUserAction } from "@/app/actions/users";
import { UsersList } from "./users-list";
import type { AdminUser } from "@/lib/auth/users";

vi.mock("@/app/actions/users", () => ({
  assignUserAction: vi.fn(async () => ({ ok: true })),
  setUserStatusAction: vi.fn(async () => ({ ok: true })),
}));
vi.mock("next/navigation", () => ({ useRouter: () => ({ refresh: vi.fn(), push: vi.fn() }) }));

const users: AdminUser[] = [
  { id: "me", email: "jdoe@example.edu", role: "admin", status: "active", tenantId: null },
  { id: "u2", email: "asmith42@example.edu", role: "user", status: "active", tenantId: "t1" },
  { id: "u3", email: "rpatel@example.edu", role: "user", status: "active", tenantId: null },
  { id: "u4", email: "lnguyen18@example.edu", role: "user", status: "pending", tenantId: null },
];

// u2 is linked to rcusers, as before memberships, and is also a manager of class.
const access = {
  u2: [
    { id: "t1", name: "rcusers", level: "linked" as const, personal: false },
    { id: "t2", name: "class", level: "manager" as const, personal: false },
  ],
};

let root: Root;
let host: HTMLDivElement;
beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
});

describe("users", () => {
  it("puts approvals first and says what each person can reach", async () => {
    await act(async () => root.render(<UsersList users={users} tenants={[{ id: "t1", name: "rcusers" }, { id: "t2", name: "class" }]} access={access} me="me" />));
    const approvals = host.querySelector('[aria-label="Waiting for approval"]')!;
    expect(approvals.textContent).toContain("lnguyen18@example.edu");
    const people = host.querySelector('[aria-label="People"]')!;
    expect(people.textContent).toContain("Portal · rcusers +1");
    // Both tenants, each with what they are in it.
    expect(people.textContent).toContain("rcuserslinked");
    expect(people.textContent).toContain("classmanager");
    expect(people.textContent).toContain("Nothing yet: no tenant");
    expect(people.textContent).not.toContain("lnguyen18@example.edu");
    expect(host.textContent).toContain("1 can't reach anything yet");
  });

  it("approves with the chosen role, and Not now leaves them waiting", async () => {
    await act(async () => root.render(<UsersList users={users} tenants={[{ id: "t1", name: "rcusers" }, { id: "t2", name: "class" }]} access={access} me="me" />));
    const approve = [...host.querySelectorAll("button")].find((b) => b.textContent === "Approve")!;
    await act(async () => approve.click());
    expect(assignUserAction).toHaveBeenCalledWith({ id: "u4", role: "user", tenants: undefined, known: [] });
    await act(async () => [...host.querySelectorAll("button")].find((b) => b.textContent === "Not now")!.click());
    expect(host.querySelector('[aria-label="Waiting for approval"]')!.textContent).not.toContain("lnguyen18@example.edu");
  });
});
