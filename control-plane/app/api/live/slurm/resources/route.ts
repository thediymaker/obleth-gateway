import { obleth } from "@/lib/obleth";
import { liveRoute } from "@/lib/auth/guard";

export const GET = liveRoute((req) => obleth.slurmResources(req.nextUrl.searchParams.get("cluster") ?? undefined));
