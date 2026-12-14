import { describe, expect, it } from "vitest";
import { ownersById, visibleKeys } from "./portal-keys";

const ME = { issuer: "https://idp.example", subject: "me" };
const keys = [{ id: "mine" }, { id: "theirs" }, { id: "same-subject-other-issuer" }, { id: "plain" }];
const owners = ownersById([
  { id: "mine", owner_issuer: ME.issuer, owner_subject: ME.subject },
  { id: "theirs", owner_issuer: ME.issuer, owner_subject: "them" },
  { id: "same-subject-other-issuer", owner_issuer: "https://other.example", owner_subject: ME.subject },
]);
const ids = (list: { id: string }[]) => list.map((k) => k.id);

describe("visibleKeys", () => {
  it("gives a member the keys they made, matched on issuer and subject both", () => {
    expect(ids(visibleKeys(keys, owners, "member", ME))).toEqual(["mine"]);
  });
  it("gives a member with no identity nothing", () => {
    expect(visibleKeys(keys, owners, "member", null)).toEqual([]);
  });
  it("gives a linked account the keys nobody is recorded as having made", () => {
    expect(ids(visibleKeys(keys, owners, "linked", ME))).toEqual(["plain"]);
    expect(ids(visibleKeys(keys, owners, "linked", null))).toEqual(["plain"]);
  });
  it("gives a manager and a personal tenant's owner every key", () => {
    expect(visibleKeys(keys, owners, "manager", ME)).toHaveLength(4);
    expect(visibleKeys(keys, owners, "owner", ME)).toHaveLength(4);
  });
});
