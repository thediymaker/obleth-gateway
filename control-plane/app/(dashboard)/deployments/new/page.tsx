import { NewDeployment } from "@/components/deployments/new-deployment";
import { requireAdmin } from "@/lib/auth/roles";
import { obleth, type DeploymentLaunch, type ModelRoute, type SlurmClusterView } from "@/lib/obleth";
import { DEFAULT_CLUSTER } from "@/lib/deployments-model";
import { clusterValuesFrom } from "@/lib/recipe-inputs";
import { safe } from "@/lib/safe";
import { loadRecipeCards } from "@/lib/sbatch-recipes";

export const dynamic = "force-dynamic";

export default async function NewDeploymentPage({ searchParams }: { searchParams: Promise<{ recipe?: string; cluster?: string }> }) {
  await requireAdmin();
  const { recipe, cluster } = await searchParams;
  const [recipes, models, clusters, launches] = await Promise.all([
    loadRecipeCards(),
    safe(obleth.listModels(), [] as ModelRoute[]),
    obleth.getSlurmClusters().then((v): SlurmClusterView[] | undefined => v.clusters, () => undefined),
    // Recent launches across all recipes: the form learns from its own recipe's
    // and reads cluster-wide facts (queue waits, failing nodes) from the rest.
    safe(obleth.listDeploymentLaunches({ limit: 500 }), [] as DeploymentLaunch[]),
  ]);
  const taken = models.flatMap((m) => [m.model_name, ...(m.aliases ?? [])]);
  // The cluster to launch on: the one the link names, else the first that is on.
  const on = clusters?.filter((c) => c.enabled) ?? [];
  const slurm = clusters && (on.find((c) => c.name === cluster) ?? on[0] ?? clusters[0] ?? null);
  // What other clusters' launches learned (accounts, queue waits, bad nodes) doesn't apply here.
  const here = launches.filter((l) => !slurm || (l.cluster ?? DEFAULT_CLUSTER) === slurm.name);
  // undefined: the settings couldn't be read, which isn't the same as Slurm being off.
  return <NewDeployment key={slurm?.name} recipes={recipes} takenNames={taken} slurmOn={!!slurm?.enabled} slurm={slurm} clusters={on.map((c) => c.name)} initialRecipe={recipe} cluster={clusterValuesFrom(slurm?.cluster_defaults)} launches={here} />;
}
