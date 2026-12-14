import { memberIdentities } from "@/lib/auth/personal";
import { listUsers, type AdminUser } from "@/lib/auth/users";
import { obleth, type Tenant } from "@/lib/obleth";
import { accounts, type Member } from "@/lib/obleth-accounts";
import { buildPeople, type People } from "@/lib/people";
import { safe } from "@/lib/safe";

export interface PeopleData extends People {
  users: AdminUser[];
  tenants: Tenant[];
  /**
   * False when the gateway's memberships could not be read. The page then
   * shows the links it knows and must not offer to change who is where: it
   * would be working from an incomplete picture.
   */
  complete: boolean;
}

/** Accounts, tenants and who is in which, for the administrator's pages. */
export async function loadPeople(): Promise<PeopleData> {
  const [users, tenants, members, identities] = await Promise.all([
    listUsers(),
    safe(obleth.listTenants(), [] as Tenant[]),
    safe(accounts.allMembers(), null as Member[] | null),
    memberIdentities(),
  ]);
  return { users, tenants, complete: members !== null, ...buildPeople(users, identities, members ?? [], tenants) };
}
