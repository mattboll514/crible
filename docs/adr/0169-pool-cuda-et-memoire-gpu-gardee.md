# ADR-0169 — Pool CUDA et mémoire GPU gardée, à la place de l'arène

- **Statut** : Accepté (par anticipation le 2026-12-18, puis confirmé par le propriétaire après la revue de la 1.2.1, le 2026-12-18 : « les ADR sont acceptés »)
- **Date** : 2026-12-18 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), tâche `BORNER-MEMOIRE-GPU` de la version 1.2.1 (ticket 08 du projet client)
- **Remplace** : — (remplace l'option d'arène que le code de la 1.2.0 passait sous ADR-0163, sans modifier le corps de l'ADR)

## Contexte

Sur le DGX Spark du projet client, la mémoire est unifiée (121 Gio) et partagée avec le LLM de production, avec Docling et avec
d'autres services. La 1.2.0 prend de la mémoire GPU et ne la rend jamais (ticket 08). Sur une instance neuve, mesurée par
le banc `crible-repro` le 2026-12-18 :

| Étape | GPU tenu par Crible |
|---|---|
| démarrage, encodeur et reranker chargés | 6 368 Mio |
| chargement de 1 117 passages | 12 530 Mio |
| 100 reclassements à 20 candidats | 14 586 Mio |
| 20 s d'inactivité, puis suppression de l'index | 14 578 Mio |
| après tout le banc (ticket 08) | 19 728 Mio |

L'arène par défaut d'ONNX Runtime double ses blocs et ne rend rien au pilote. Le code de la 1.2.0 passait l'option
`CUDAExecutionProvider.arena_extend_strategy = kSameAsRequested`, pour éviter un `out of memory` vu à l'essai du
2026-12-14. Le CUDA Plugin EP 0.3.0 lit ses options d'arène sous le préfixe `arena.` (`arena.extend_strategy`,
`arena.max_mem`, `arena.use_cuda_mempool`, `arena.cuda_mempool_release_threshold`…) : la clé `arena_extend_strategy`
n'était pas lue, et l'option n'avait aucun effet.

Six variantes ont été mesurées le 2026-12-18 sur une instance d'essai à côté de l'instance du projet client, avec le même banc (création,
chargement des 1 117 passages, 5 séries de 20 reclassements à 20 candidats, 20 s d'inactivité) :

| Variante | GPU après le banc | Reranker, p50 | Chargement |
|---|---|---|---|
| E0, options de la 1.2.0 (témoin) | 14 610 Mio | 544 ms | 40 s |
| E1, `arena.extend_strategy = 1` (bien nommée) | 17 037 Mio | 550 ms | 41 s |
| E2, `arena.max_mem = 2 Gio` | démarrage refusé (préchauffage du reranker : `Memory allocation failed`) | — | — |
| E3, pool CUDA, 0 octet gardé | 2 900 Mio | 669 ms | 55 s |
| E4, rétrécissement de l'arène après chaque appel | 2 880 Mio | 750 ms | 55 s |
| E5, pool CUDA, 4 Gio gardés | **4 308 Mio** | **552 ms** | 48 s |
| E6, pool CUDA, 2 Gio gardés | 2 900 Mio | 681 ms | 54 s |

Une borne dure (E2) fait échouer le préchauffage : elle n'est pas un réglage sûr. Rendre toute la mémoire après chaque
appel (E3, E4) borne bien, mais coûte de 23 à 38 % de latence au reranker. Le pool CUDA qui garde 4 Gio (E5) tient la
mémoire au tiers de la 1.2.0, la garde plate à l'inactivité, et coûte 1,5 % de latence au reranker.

## Décision

1. **Toutes les sessions CUDA allouent dans un pool CUDA** (`cudaMallocAsync`) : options
   `CUDAExecutionProvider.arena.use_cuda_mempool = 1` et `CUDAExecutionProvider.arena.cuda_mempool_release_threshold`.
   Après chaque exécution, le pool rend au pilote ce qu'il tient au-delà du seuil. L'option `arena_extend_strategy` de
   la 1.2.0, sans effet, est retirée.
2. **Le seuil est réglable** par `[encoder].cuda_memory_kept_mib`, entier de 0 à 1 048 576 (1 Tio), **6 144 par
   défaut** (4 096 à l'acceptation, relevé par le complément du 2026-12-18 ci-dessous). La clé est facultative, écrite à sa valeur par défaut quand le fichier l'omet, pour que
   `CRIBLE_ENCODER__CUDA_MEMORY_KEPT_MIB` vise une clé existante (ADR-0097). Hors bornes, ou négative, le démarrage
   échoue en nommant la clé ou la variable. Sur le processeur, elle est acceptée et sans effet. `0` rend tout après
   chaque appel, au prix de la latence mesurée en E3.
3. **Le pic n'est pas borné.** Un paquet ou un reclassement plus gros peut faire monter le pool au-delà du seuil pendant
   l'appel ; il redescend ensuite au seuil. Une borne dure n'est pas retenue, parce qu'elle a fait échouer le
   préchauffage (E2).
4. Aucune statistique GPU n'est ajoutée à l'API : `nvidia-smi` et le banc la lisent du dehors.

## Conséquences

- `docs/07-stack-et-deploiement.md` : clé dans la configuration et puce de l'image CUDA ; `docker/crible.example.toml`.
- Tests : `crible-encode` (`cuda_options` sous l'option `cuda`, borne de `select_device`) et `crible-server` (défaut,
  surcharge, bornes de la clé). La preuve de mémoire est le banc `crible-repro` sur l'image 1.2.1 (`memoire`, `tout`).
- La première exécution après une période calme demande de nouveau la mémoire au pilote : le chargement est un peu
  plus lent (48 s contre 40 s pour 1 117 passages).
- Le risque du `out of memory` de 2026-12-14 change de forme : le pool ne double plus ses blocs, et la mémoire rendue
  reste disponible aux autres services du GPU.

## Complément du 2026-12-18 (soir) : défaut relevé à 6 144 Mio

Le banc complet sur l'image 1.2.1 (`tout`, instance d'essai neuve) a montré une régression que le banc des variantes
ne mesurait pas : **le premier encodage d'une requête hybride passe de 11 ms (1.2.0) à 47 ms** avec 4 096 Mio gardés,
et le reclassement à 40 candidats de 1 111 à 1 397 ms. Les poids des modèles et leur mémoire de travail dépassent
4 Gio : le pool rend au pilote, après chaque appel, une mémoire qu'il redemande à l'appel suivant. Les rangs ne
changent pas.

Mesures sur la même instance d'essai, après la création d'un index et le chargement des 1 117 passages (213 requêtes
hybrides neuves, 10 requêtes reclassées à 40 candidats) :

| Seuil | Hybride, p50 | Reranker, p50 | GPU gardé | Chargement |
|---|---|---|---|---|
| 1.2.0, arène | 11 ms | 1 356 ms | 14 808 Mio | 40 s |
| 4 096 Mio | 47 ms | 1 103 ms | 4 308 Mio | 48 s |
| 6 144 Mio | 11 ms | 1 089 ms | 6 356 Mio | 41 s |
| 8 192 Mio | 12 ms | 1 064 ms | 8 308 Mio | 40 s |
| 12 288 Mio et 1 Tio | 11 ms | 1 054 à 1 094 ms | 8 308 Mio | 40 s |

La limite mémoire du conteneur (`--memory 24g`) n'y est pour rien : sans elle, 49 ms à 4 096 Mio.

**Décision** : le défaut de `[encoder].cuda_memory_kept_mib` passe à **6 144**, le plus petit seuil mesuré qui rend la
latence de la 1.2.0. Il garde 6,2 Gio au lieu de 14,5 Gio en 1.2.0. Un exploitant qui veut moins de mémoire baisse le
seuil en connaissant son prix (47 ms par requête hybride à 4 096). Le défaut 4 096 n'a jamais été publié.

