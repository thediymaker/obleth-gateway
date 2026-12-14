import { UsersList } from "@/components/access/users-list";
import { requireAdmin } from "@/lib/auth/roles";
import { loadPeople } from "@/lib/people-data";

export const dynamic = "force-dynamic";

export default async function UsersPage() {
  const me = await requireAdmin();
  const people = await loadPeople();
  return (
    <UsersList
      users={people.users}
      // A personal tenant is its owner's alone, so it is never one to put someone in.
      tenants={people.tenants.filter((t) => t.kind !== "personal").map((t) => ({ id: t.id, name: t.name })).sort((a, b) => a.name.localeCompare(b.name))}
      access={people.byUser}
      complete={people.complete}
      me={me.id}
    />
  );
}
