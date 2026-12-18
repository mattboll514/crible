# MES-02 — Latence du scan binaire selon la taille du pool

## Campagne du 2026-10-27

- **Tâche** : `MESURER-LATENCE-DENSE` (P4), mesure MES-02.
- **Commit** : `5542ac095e4404cf2a4ff294309fbf95dfe50df2`, branche `tache/MESURER-LATENCE-DENSE`.
  **Aucun code de production n'a été modifié pendant la campagne.** L'exemple
  `crates/crible/examples/dense_latency.rs`, les scripts `tools/bench/mes02/` et leur entrée pytest
  dans `tools/pyproject.toml` sont **neufs et non commités au moment de la mesure** : la campagne porte
  donc sur `5542ac0` plus ce harnais, sans changement dans `crates/*/src/`.
- **Machine** : MacBook Air M3, 8 cœurs, 24 Go, macOS 15.7.7 (24G720), APFS, **natif**, pas de conteneur.
  Charge au départ : `3.28 3.53 3.59` (`data/mes02/raw/conditions-start.txt`) ; `mediaanalysisd` occupait
  environ un cœur, Lightroom, `mds_stores` et la session de l'agent tournaient aussi. La machine n'était
  donc **pas** au repos : les chiffres sont ceux d'un poste de travail actif, pas d'une machine dédiée.
- **Jeu de données** : `synth-large` (8 600 000 passages, 768 dimensions, vecteurs aléatoires normalisés),
  génération 2, époque 1. La copie de mesure `data/mes02/indexes/synth-large` (17 Go, gitignorée) porte
  **7 740 000 passages vivants** et 860 000 morts, répartis sur un seul segment `seg-large-0001`.
  Codes binaires : 825 600 000 octets. Bitmaps et colonnes : 361 661 936 octets
  (`live` 1 082 408, `keywords` 16 579 528, `columns` 344 000 000).
- **Requêtes** : 300 vecteurs `f32` de 768 composantes, graine 20261021, flux 7 du générateur,
  loi normale centrée réduite normalisée sur la sphère unité, distincts, SHA-256 de la matrice
  `03cb2a2b3bb7951892179ee8d612b0970626f0f041fe6b3e18c2f0393452948b`
  (`data/mes02/queries.json`, écrit par `tools/bench/mes02/mes02_queries.py`).
- **Configuration** : copie de mesure avec `search.exact_threshold = 0` et `search.scan = "binary"`,
  donc **BINARY sur chaque point** ; `candidates_per_branch = 100` (k) ; `rescore_candidates = 1000` ;
  8 fils de scan (`ScanPool`). Le mode `scan` du harnais ne mesure **que le scan**, sans rescoring ni
  payload.

### Protocole

Le protocole est celui d'**ADR-0077**. Les pools sont construits par le harnais, pas par un filtre :
`contiguous` prend une fenêtre de `size` identifiants vivants consécutifs à partir du tiers de la liste
des vivants ; `dispersed` tire `size` positions uniformément dans toute la liste des vivants, avec la
graine 2026, puis les trie. `full` est le bitmap des vivants entier.

Commandes, depuis la racine du dépôt (la recette complète est `tools/bench/mes02/run.sh`) :

```
cargo build --release --example dense_latency
H=./target/release/examples/dense_latency
I="--data data/mes02 --index synth-large --vectors data/mes02/queries.f32"
$H scan $I --out data/mes02/raw/scan-main.json
$H scan $I --sizes all --out data/mes02/raw/scan-all.json
$H scan $I --force-traversal dense  --out data/mes02/raw/scan-forced-dense.json
$H scan $I --force-traversal sparse --out data/mes02/raw/scan-forced-sparse.json
$H exact $I --out data/mes02/raw/exact.json
$H compare $I --filter '{"categorie":"cat-01"}' --out data/mes02/raw/compare-cat01.json
$H compare $I --out data/mes02/raw/compare-all.json
```

Les campagnes `scan-main` et `scan-all` valent 300 requêtes × 3 passages = **900 échantillons** par
point, sur les tailles 1 k, 10 k, 100 k et 1 M vivants en pool contigu et dispersé, puis sur le pool
complet (7,74 M), **à N = 1000, 2000 et 5000**. Les campagnes forcées (`scan-forced-dense`,
`scan-forced-sparse`) ne portent que sur **N = 1000**, comme le tableau des parcours forcés le montre.
Les percentiles sont ceux d'ADR-0077 : **rang le plus proche**, `ceil(ratio × n)`, sans interpolation.
Aucun passage n'est écarté : `tools/bench/mes02/mes02_analyze.py` recalcule chaque percentile à partir
des durées par requête et **refuse** un chiffre qui diffère du résumé écrit par le harnais.

**Le scan n'a pas d'état froid**, et le rapport l'écrit comme ADR-0077, décision 2, l'exige : ses codes
binaires sont chargés en RAM à l'ouverture et parcourus en entier à chaque requête (ADR-0069,
décision 3), si bien qu'aucune lecture de disque ne s'y intercale. La campagne ne mesure donc aucun
froid pour le scan, et les deux séries froides d'ADR-0077 ne portent que sur le rescoring (MES-03).

Deux écarts au protocole d'ADR-0077, déclarés :

- **Pas de passage d'échauffement séparé**, alors que la décision 4 du protocole écrit « après
  échauffement ». L'écart entre les trois passages d'un même point n'est pas négligeable. Il est donné
  sur les **45 points de la campagne**, séries automatiques et forcées séparées. Sur les **27 points
  automatiques** (`scan-main` et `scan-all`), les p50 par passage s'écartent de 0,0 % à **19,1 %**. Les
  plus grands écarts relatifs y sont sur les petits pools et sur 1 M dispersé — 1 k contigu à N = 5000 :
  48,08 / 47,54 / 56,62 µs, 19,1 % pour 9,1 µs ; 1 k contigu à N = 1000 : 11,1 % (6,0 µs) ; 1 k
  dispersé à N = 5000 : 9,0 % (4,4 µs) ; 1 M dispersé à N = 1000 : 11,42 / 11,70 / 12,31 ms, 7,8 %
  (0,89 ms). Les pools de 10 k à 100 k restent sous **3,2 %** (10 k contigu, N = 2000) et sous
  **27,2 µs** (100 k dispersé, N = 2000 : 1 737,96 / 1 765,12 / 1 749,00 µs) ; 1 M contigu sous 2,2 % (119 µs) ; le pool complet va de 0,6 % à
  4,9 %, soit **1,91 ms** à N = 1000 (38 856,67 / 40 343,50 / 40 763,75 µs). Sur les **18 points forcés**
  (`scan-forced-dense` et `scan-forced-sparse`, tous à N = 1000), l'étendue va de 0,2 % à **19,1 %**, et
  c'est là que se trouve le plus grand écart absolu de la campagne : pool complet, clairsemé forcé,
  32 688,54 / 37 617,88 / 38 939,29 µs, soit **6,25 ms** ; puis 7,8 % (pool complet, dense forcé,
  3,49 ms), 7,0 % (100 k dispersé, clairsemé forcé, 87,8 µs) et 6,9 % (1 M dispersé, dense forcé,
  1,98 ms). Le premier passage n'est le plus lent que sur **6 points sur 27** dans les séries
  automatiques et **2 sur 18** dans les forcées, soit **8 sur 45** : rien ne prouve qu'un échauffement
  écarté aurait changé ces chiffres, et les 900 échantillons incluent ce premier passage sans le
  retirer. L'écart reste un écart au protocole : il est mesuré, borné, et non rattrapé par un rejeu
  complet de la campagne.
- **La machine n'était pas au repos** (charge 3,3, autres applications actives). L'écart entre deux
  exécutions du même point est visible : le pool complet mesure 40,0 ms en parcours automatique et
  46,5 ms en parcours dense forcé, soit **16,1 % de dispersion inter-exécutions**
  (46,469 / 40,037 = 1,161). C'est le ratio de référence retenu partout ci-dessous.

Contrôles :

- **La réplique du harnais rend le même résultat que le moteur.** Le harnais ne peut pas construire un
  `Pool` arbitraire par l'API publique ; ADR-0077, décision 3, autorise donc une réplique du scan
  (précédent MES-13). Le mode `compare` ancre la réplique au moteur : sur un pool de 537 500 vivants
  (filtre `categorie = cat-01`) et sur les 7 740 000 vivants, les dix premiers résultats ont les mêmes
  clés et les mêmes scores, `plan binary` dans les deux cas. Le filtre `cat-01` est le seul rempli de
  `synth-large` ; ses identifiants internes sont entrelacés (`iid % 16`), donc ce pool est **dispersé**,
  et il ne sert qu'au contrôle, jamais de point de mesure. Les documents bruts de ce contrôle sont
  gitignorés ; leur **résumé est versionné** dans l'artefact, clé `controls` :
  `MES-02-latence-scan-binaire.2026-10-27.json` donne, pour `compare-cat01` et `compare-all`, le pool
  (537 500 et 7 740 000), le plan (`binary`), `identical: true` et la taille du haut de liste (10).
- **La CLI publique donne le même résultat que le moteur.** `crible search --vector-file` sur la même
  première requête rend les mêmes dix clés et les mêmes scores, avec et sans filtre, sur 537 500 et
  7 740 000 passages. Le même artefact, clé `controls.cli`, enregistre `same_keys_as_engine: true` et
  `max_score_delta: 0.0` pour `cli-cat01` et `cli-all`.

### Résultats

Les durées brutes par requête, passage par passage, sont dans
`MES-02-latence-scan-binaire.2026-10-27.json` ; les documents du harnais sont dans `data/mes02/raw/`.

Scan seul, en millisecondes, 900 échantillons par point, 8 fils.

| Pool | Forme | Parcours | p50 | p95 | p99 | max |
|---|---|---|---|---|---|---|
| 1 000 | contigu | dense | 0,055 | 0,089 | 0,118 | 0,206 |
| 1 000 | dispersé | clairsemé | 0,063 | 0,097 | 0,130 | 0,267 |
| 10 000 | contigu | dense | 0,375 | 0,431 | 0,462 | 0,509 |
| 10 000 | dispersé | clairsemé | 0,400 | 0,467 | 0,508 | 1,123 |
| 100 000 | contigu | dense | 0,978 | 1,061 | 1,085 | 1,230 |
| 100 000 | dispersé | clairsemé | 1,261 | 1,399 | 1,524 | 4,043 |
| 1 000 000 | contigu | dense | 4,942 | 5,370 | 5,617 | 8,899 |
| 1 000 000 | dispersé | clairsemé | 11,785 | 14,081 | 19,353 | 24,716 |
| 7 740 000 | complet | dense | 40,037 | 44,132 | 45,743 | 52,590 |

Parcours automatique : la règle d'ADR-0071 (dense dès que la densité du pool atteint 50 %) choisit
**dense** sur les pools contigus et sur le pool complet, **clairsemé** sur les pools dispersés.

Effet de N, p50 en millisecondes (les tailles de pool croissent plus vite que N : le tas de candidats
sature dès que `pool > N`).

| Pool | Forme | N = 1000 | N = 2000 | N = 5000 | 1000 → 5000 |
|---|---|---|---|---|---|
| 1 000 | contigu | 0,055 | 0,058 | 0,049 | bruit |
| 1 000 | dispersé | 0,063 | 0,060 | 0,051 | bruit |
| 10 000 | contigu | 0,375 | 0,408 | 0,402 | +7 % |
| 10 000 | dispersé | 0,400 | 0,437 | 0,438 | +10 % |
| 100 000 | contigu | 0,978 | 1,389 | 2,303 | +135 % |
| 100 000 | dispersé | 1,261 | 1,752 | 2,791 | +121 % |
| 1 000 000 | contigu | 4,942 | 5,500 | 7,155 | +45 % |
| 1 000 000 | dispersé | 11,785 | 12,415 | 14,159 | +20 % |
| 7 740 000 | complet | 40,037 | 42,134 | 44,578 | +11 % |

Parcours forcés, N = 1000, p50 / p95 / p99 en millisecondes. Le parcours forcé est celui d'ADR-0071
appliqué contre la règle, pour chiffrer ce que la règle évite.

| Pool | Forme | dense forcé | clairsemé forcé |
|---|---|---|---|
| 1 000 | contigu | 0,055 / 0,089 / 0,121 | 0,056 / 0,103 / 0,135 |
| 1 000 | dispersé | **17,452** / 19,127 / 20,016 | 0,051 / 0,090 / 0,113 |
| 10 000 | contigu | 0,375 / 0,433 / 0,464 | 0,376 / 0,433 / 0,463 |
| 10 000 | dispersé | **21,495** / 24,760 / 29,171 | 0,404 / 0,464 / 0,505 |
| 100 000 | contigu | 0,984 / 1,072 / 1,126 | 0,991 / 1,064 / 1,088 |
| 100 000 | dispersé | **27,612** / 32,633 / 37,264 | 1,276 / 1,506 / 1,651 |
| 1 000 000 | contigu | 5,338 / 5,935 / 6,151 | 4,709 / 4,994 / 5,258 |
| 1 000 000 | dispersé | **29,215** / 34,144 / 35,431 | 11,421 / 12,916 / 13,754 |
| 7 740 000 | complet | 46,469 / 52,125 / 53,958 | 37,495 / 41,721 / 43,474 |

EXACT au point de bascule (pool égal à N, k = 100), en microsecondes, 900 échantillons. C'est la
colonne « EXACT » demandée par ADR-0077 pour situer le seuil d'ADR-0074 ; les scores viennent de
`ExactSearcher::score_slice` répliqué, sans lecture de clé, et aucun ex æquo de score n'a été
rencontré. Trois limites de cette colonne, déclarées : elle est **une réplique non ancrée** — le mode
`compare` n'ancre que le scan et le rescoring, faute d'un moyen public de forcer EXACT sur un pool
arbitraire ;
elle est **pessimiste**, parce que chaque ligne `f16` est copiée dans un tampon réutilisé alors que le
moteur passe la tranche mmap directement au produit scalaire ; et son pool est **toujours contigu**
(`Shape::Contiguous`), ce qui la rend optimiste sur ce point. Les trois effets vont en sens contraire et
ne sont pas chiffrés séparément : ces chiffres situent un ordre de grandeur, ils ne notent pas EXACT.

| Pool | k | p50 | p95 | p99 | max |
|---|---|---|---|---|---|
| 1 000 | 100 | 74 | 127 | 170 | 1 707 |
| 2 000 | 100 | 137 | 213 | 245 | 2 685 |
| 5 000 | 100 | 266 | 344 | 390 | 3 893 |

### Conclusion

**Le budget de `docs/03-recherche.md` est tenu sur le pool complet et manqué sur un pool dispersé de
1 M.** Le tableau de budget donne « 20 à 80 ms » pour 8,6 M passages et « quelques ms » pour un pool de
1 M :

- à **7 740 000 vivants**, le scan mesure **40,0 ms en p50 et 44,1 ms en p95**, dans la fourchette
  20 à 80 ms, plutôt vers le bas ;
- à **1 M contigus**, il mesure **4,9 ms en p50 et 5,4 ms en p95**, ce qui tient « quelques ms » ;
- à **1 M dispersés**, il mesure **11,8 ms en p50 et 14,1 ms en p95**, soit **2,4 fois** le pool contigu
  et le double de « quelques ms ». Le budget n'est tenu que si les passages d'un pool de 1 M sont
  contigus dans l'espace des iid, ce que rien ne garantit après un filtre.

Ce que la mesure établit :

- **Le coût suit la taille du pool, pas le nombre de candidats.** À N = 1000, passer de 1 k à 1 M
  multiplie le p50 par 90 en contigu (0,055 → 4,942 ms) et par 187 en dispersé (0,063 → 11,785 ms) ;
  passer de N = 1000 à N = 5000 ne coûte que +11 % sur le pool complet et +45 % sur 1 M contigu. Le tas
  de candidats pèse donc peu devant le parcours, sauf quand `pool / N` devient petit (100 k : +135 %).
- **La dispersion coûte cher, et de plus en plus.** Le rapport dispersé / contigu vaut 1,15 à 1 k,
  1,07 à 10 k, 1,29 à 100 k et **2,4 à 1 M** : le parcours clairsemé saute d'un bloc de 64 codes à
  l'autre, et la part des sauts croît avec l'étalement du pool.
- **Le parcours dense sur un pool dispersé est un piège de facteur 340.** À 1 k dispersé, dense forcé
  coûte 17,5 ms contre 0,051 ms en clairsemé ; à 1 M, 29,2 contre 11,4 ms. La règle d'ADR-0071 évite
  correctement ce cas.
- **Deux inversions du parcours, une seule dans la bande de dispersion.** Sur le pool complet,
  clairsemé forcé (37,495 ms) est plus rapide que dense forcé (46,469 ms), soit **−19,3 %**
  (37,495 / 46,469 = 0,807), alors que la règle d'ADR-0071 choisit dense à 100 % de densité. À
  **1 M contigu**, le même ordre s'inverse : clairsemé forcé 4,709 ms contre dense forcé 5,338 ms
  (**−11,8 %**, 4,709 / 5,338 = 0,882), et 4,942 ms en dense automatique. ADR-0077, section « À
  surveiller », nomme exactement ce second cas — « si le parcours clairsemé dépasse le dense sur un
  pool contigu de 1 M » : la condition est remplie littéralement. Les deux écarts ne se situent pas au
  même niveau devant la **dispersion inter-exécutions du même pool, 16,1 %** (dense forcé 46,469 contre
  dense automatique 40,037 ; 46,469 / 40,037 = 1,161) : **−11,8 % reste dans cette dispersion** (11,8
  < 16,1), alors que **−19,3 % la dépasse** (19,3 > 16,1). Ce second écart vient d'une **exécution
  unique** de chaque parcours, sans alternance, et la mesure ne tranche donc pas. Elle signale que la
  règle « dense dès 50 % » n'est démontrée ni sur le pool complet ni sur un pool contigu de 1 M, et que
  ces deux cas méritent des exécutions alternées (dense, clairsemé, dense, clairsemé).
- **Sous quelques milliers de passages, EXACT est bien moins cher que BINARY suivi du rescoring.**
  EXACT à pool = 1000 coûte 74 µs en p50, contre 55 µs de scan plus un rescoring de 29,8 ms (MES-03)
  avec les mêmes 1000 candidats. Cela conforte le seuil d'ADR-0074 (1000) ; la mesure ne dit rien du
  point de croisement au-delà de 5 000, faute de point EXACT plus grand.

Ce que la mesure **ne** permet pas d'affirmer :

- la tenue du budget dans un conteneur (P8) ni sur le Mac mini : les chiffres sont natifs, sur un
  MacBook Air chargé ;
- l'effet d'un modèle réel sur le scan : `synth-large` a des vecteurs aléatoires, et seuls les codes
  binaires sont parcourus, donc la loi des vecteurs ne change pas le coût ;
- la généralité du rapport dispersé / contigu : `synth-large` est un seul segment de 8,6 M
  identifiants ; un index découpé en plusieurs segments ou compacté (identifiants renumérotés et
  denses) donnerait d'autres pools contigus.

**Proposition, à valider par le propriétaire** : instruire par un ADR les deux cas où le parcours
clairsemé devance le dense — le pool complet de 7,74 M et le pool contigu de 1 M — que la règle
d'ADR-0071 tranche aujourd'hui en faveur du dense. La mesure penche du côté du clairsemé : **−11,8 %**
sur 1 M contigu reste dans la dispersion inter-exécutions de 16,1 %, mais **−19,3 %** sur le pool
complet la dépasse. Les deux écarts viennent d'une exécution unique de chaque parcours : il faut soit
une série alternée (dense, clairsemé, dense, clairsemé) sur ces deux pools, soit laisser la règle en
l'état en la déclarant non mesurée sur ces points. Le second cas est celui qu'ADR-0077 a explicitement
mis sous surveillance ; ne pas l'instruire laisserait cette surveillance ouverte sans réponse.

## Complément du 2026-10-27 — parcours dense et clairsemé, passes alternées

La proposition ci-dessus a été instruite le même jour par une campagne dédiée, hors plan, sur la
même copie de mesure : `docs/mesures/MES-02-parcours-dense-clairseme.md` (artefact
`MES-02-parcours-dense-clairseme.2026-10-27.json`, mode `cross` du harnais `dense_latency`, recette
`tools/bench/mes02/run-parcours.sh`). Elle exécute les deux parcours **en alternance** dans une même
paire, après une passe d'échauffement séparée, sur des pools construits à densité donnée (10, 25,
40, 50, 60, 75 et 90 % de plage d'iid, à 1 M et 7,74 M d'iid) et sur les deux pools de cette campagne,
à N = 5000 et, sur ces deux pools, à N = 1000.

Résultat : **le clairsemé n'est jamais plus lent : dix-sept gains et un match nul** sur les 18 points ; l'inversion du pool
complet est confirmée (−19,2 % à N = 5000, −21,7 % à N = 1000), et celle de 1 M contigu se réduit à un
match nul à N = 1000 puis à −5,6 % à N = 5000. La conclusion sur le seuil d'ADR-0071, et la
proposition qui en découle, sont dans ce rapport dédié ; ce complément ne les reprend pas.

## Campagne en conteneur (P8, ADR-0135) — 2026-11-03

- **Tâche** : `MESURER-EN-CONTENEUR-MAC` (P8), passe A, mesure MES-02.
- **Commit** : `3fb33439aa3349a31593b8281920af7ce51938bb`, branche
  `tache/MESURER-EN-CONTENEUR-MAC`. **Aucun code de production n'a été modifié.** L'exemple
  `crates/crible/examples/dense_latency.rs` est modifié pour Linux (éviction `madvise`/`fadvise`,
  `mincore`, lecture cgroup, `--evict`, `--engine-limit`) et **non commité au moment de la mesure** :
  la campagne porte sur ce commit plus ce harnais. Binaire `crible` du conteneur, SHA-256
  `a9658ecbe10d78ed2fd11dd6d7a8263109830cda2d3ed9fc7833c89a5a399c54` ; harnais,
  `0eb8487f53a64bc20b3438d69c725e29e8759dcae759d4e93a5f43821307c4fe`.
- **Machine** : MacBook Air M3, 8 cœurs, 24 Go, macOS 15.7.7 (24G720), **en conteneur** : Docker
  Desktop 28.5.1, VM Linux `aarch64` de **12 529 836 032 octets (11,67 Gio)** de RAM et **8 vCPU**,
  **page de 4 096 octets**, volume Docker nommé `crible-mes-p8-data` monté sur `/data`, aucun montage
  d'hôte, **aucune limite `--memory`** (`memory.max = max`). La charge de l'hôte n'a pas été relevée
  pendant la campagne, contrairement aux campagnes natives : c'est une limite déclarée.
- **Jeu de données** : `synth-large`, génération 2, époque 1, **7 740 000 passages vivants** et
  860 000 morts sur un segment `seg-large-0001` de 8 600 000 vecteurs `f16` (13 209 600 000 octets),
  copie de mesure portant `exact_threshold = 0` et `scan = "binary"`. Codes binaires :
  825 600 000 octets. Bitmaps et colonnes : 361 661 936 octets. Une seconde copie,
  `synth-large-9seg`, a été construite par `crible compact` en **8 segments** d'au plus 1 M passages
  (13 min 47 s), pour le cas « nombre de segments réel » de la décision 2 d'ADR-0135 ; **elle n'a pas
  été mesurée dans cette passe**, ce qui est déclaré plus bas.
- **Requêtes** : les 300 vecteurs `f32` d'ADR-0077, graine 20261021, flux 7, SHA-256 de la matrice
  `03cb2a2b3bb7951892179ee8d612b0970626f0f041fe6b3e18c2f0393452948b`, identique aux campagnes
  natives. `queries.f32` est copié dans le volume et lu par le harnais.
- **Configuration** : `candidates_per_branch = 100` (k), 8 fils de scan, mode `scan` du harnais (scan
  seul, sans rescoring ni payload). Le parcours est **clairsemé sur tous les points** : ADR-0081 a
  supprimé le parcours dense, et le harnais de ce commit n'en a plus qu'un.

### Protocole

Le protocole est celui d'ADR-0077 et d'ADR-0135 :

- **échauffement** : une passe complète de 300 requêtes, écartée, à N = 1000 puis à N = 5000
  (`warmup-scan-n1000.json`, `warmup-scan-n5000.json`, conservés) ;
- **deux exécutions indépendantes** des mêmes points (`scan-main` puis `scan-all`), **3 passes de
  300 requêtes** chacune, soit **900 échantillons par point** ;
- points : 1 k, 10 k, 100 k et 1 M vivants en pool contigu et dispersé, puis le pool complet
  (7 740 000), à **N = 1000, 2000 et 5000**, soit 54 points ;
- percentiles par rang le plus proche, `ceil(ratio × n)`, sans interpolation ; aucun échantillon
  écarté ; `tools/bench/mes-p8-conteneur/aggregate.py` recalcule chaque percentile depuis les durées
  par requête et **refuse** un chiffre qui diffère du résumé du harnais.

Commandes (recette complète : `tools/bench/mes-p8-conteneur/`, un conteneur par invocation) :

```sh
sh tools/bench/mes-p8-conteneur/prepare.sh
sh tools/bench/mes-p8-conteneur/run.sh mes02
```

soit, par N, `dense_latency scan --data /data --index synth-large --vectors /data/queries.f32
--ns <N> --out /data/raw/scan-main-n<N>.json`, puis la même chose vers `scan-all-n<N>.json`.

Écarts au protocole, déclarés :

- **Pas d'échauffement dédié à N = 2000** : les deux documents d'échauffement portent sur N = 1000 et
  N = 5000. La décision 7 d'ADR-0135 demande « une passe complète » avant chaque campagne ; elle est
  faite deux fois sur trois, et l'écart n'est pas rattrapé.
- **La copie à 8 segments n'est pas mesurée.** La décision 2 d'ADR-0135 prépare cette copie pour le
  cas multi-segments ; la passe A ne l'exerce pas. La mesure multi-segments native du 2026-10-27
  (`MES-02-parcours-dense-clairseme.md`, `synth-large-8seg` et `synth-large-multi`) reste la seule
  disponible sur ce point.
- **La charge de l'hôte n'est pas relevée**, alors que les campagnes natives la consignent. Aucun
  chiffre n'est écarté pour cette raison, mais l'écart favorable au conteneur sur les grands pools
  n'est pas attribuable sans elle.
- **Le « froid » ne s'applique pas** : les codes binaires sont en RAM et parcourus en entier à chaque
  requête (ADR-0069, décision 3). Aucune série froide n'est mesurée, comme ADR-0077 le prévoit.

### Résultats

Documents bruts : `data/mes-p8-conteneur/raw/scan-{main,all}-n{1000,2000,5000}.json` (gitignorés) ;
artefact versionné : `MES-02-latence-scan-binaire.2026-11-03.conteneur.json`, qui porte les 54 points,
leurs résumés par passe, les 900 durées par point et la référence native retenue.

Scan seul, en millisecondes, **N = 1000**, 900 échantillons par point, 8 fils, conteneur :

| Pool | Forme | Conteneur p50 / p95 / p99 / max | Référence native p50 / p95 | Écart p50 | Nature de la référence |
|---|---|---|---|---|---|
| 1 000 | contigu | 0,180 / 0,231 / 0,294 / 0,788 | 0,055 / 0,089 | +227 % | dense, **hors comparaison** |
| 1 000 | dispersé | 0,176 / 0,232 / 0,260 / 0,549 | 0,063 / 0,097 | +179 % | clairsemé |
| 10 000 | contigu | 0,487 / 0,573 / 0,670 / 1,021 | 0,375 / 0,431 | +30 % | dense, **hors comparaison** |
| 10 000 | dispersé | 0,516 / 0,576 / 0,629 / 18,284 | 0,400 / 0,467 | +29 % | clairsemé |
| 100 000 | contigu | 1,002 / 1,078 / 1,241 / 1,663 | 0,978 / 1,061 | +2,5 % | dense, **hors comparaison** |
| 100 000 | dispersé | 1,261 / 1,913 / 2,019 / 44,367 | 1,261 / 1,399 | 0,0 % | clairsemé |
| 1 000 000 | contigu | 4,026 / 4,474 / 4,818 / 5,272 | 5,445 / 6,441 | −26,1 % | clairsemé (complément) |
| 1 000 000 | dispersé | 10,910 / 12,804 / 15,506 / 25,896 | 11,785 / 14,081 | −7,4 % | clairsemé |
| 7 740 000 | complet | 27,622 / 31,201 / 33,220 / 37,574 | 39,719 / 43,204 | −30,5 % | clairsemé (complément) |

La colonne « référence » distingue deux cas. ADR-0081 a supprimé le parcours dense le 2026-10-27 ;
les trois points contigus de 1 k à 100 k n'ont donc **pas** de référence native au même parcours, et
leur écart n'est donné que pour information. Pour 1 M contigu et le pool complet, la référence est la
série **clairsemée** du complément du 2026-10-27, au même N.

Effet de N dans le conteneur, p50 en millisecondes (`scan-main`) :

| Pool | Forme | N = 1000 | N = 2000 | N = 5000 |
|---|---|---|---|---|
| 1 000 | contigu | 0,180 | 0,188 | 0,184 |
| 1 000 | dispersé | 0,176 | 0,180 | 0,181 |
| 10 000 | contigu | 0,487 | 0,537 | 0,532 |
| 10 000 | dispersé | 0,516 | 0,562 | 0,566 |
| 100 000 | contigu | 1,002 | 1,391 | 2,316 |
| 100 000 | dispersé | 1,261 | 1,892 | 2,990 |
| 1 000 000 | contigu | 4,026 | 4,805 | 6,753 |
| 1 000 000 | dispersé | 10,910 | 11,507 | 12,953 |
| 7 740 000 | complet | 27,622 | 29,271 | 33,449 |

**Dispersion.** Sur les 54 points, l'écart entre les p50 des trois passes a une médiane de **1,9 %**
et un maximum de **34,7 %** — ce maximum porte sur 1 k contigu à N = 5000, où 34,7 % valent 45 µs
(0,132 / 0,177 / 0,178 ms). Sur les 9 points du tableau à N = 1000, le maximum est de **5,4 %**
(1 k dispersé, 0,171 à 0,180 ms). Entre `scan-main` et `scan-all`, la médiane des 27 écarts vaut
**1,6 %** et le maximum **11,3 %** (pool complet, N = 5000 : 33,449 contre 37,221 ms). Cette
dispersion est plus faible que celle de la campagne native (16,1 % entre exécutions).

### Conclusion

- **Le conteneur ne change pas la nature du scan** : aucun accès disque ne s'y intercale, et les
  grands pools se comportent comme en natif. À N = 1000 et à parcours identique (dispersé), l'écart
  va de **+179 % à 1 k** — soit 0,113 ms pour un scan de 0,063 ms — à **0,0 % à 100 k** et **−7,4 % à
  1 M dispersé**, ce dernier écart restant **dans** la dispersion native de 16,1 %.
- **Deux écarts dépassent la dispersion publiée.** À parcours identique, 1 k dispersé (+179 %) et
  10 k dispersé (+29 %) la dépassent largement ; le pool complet à parcours clairsemé est
  **30,5 % plus rapide** en conteneur, au-delà des 2,2 % de dispersion de la série native
  correspondante. Les chiffres des pools contigus de 1 k à 100 k ne se comparent pas (référence
  dense) et ne sont pas comptés ici. **Aucun des deux n'a de mécanisme établi** : le coût fixe de la répartition
  sur 8 fils, de l'ordre de 0,1 ms, explique une partie des petits pools mais pas les 100 k ; la
  campagne native du complément a été prise sous une charge montée de 2,28 à 6,62, ce qui est un
  candidat pour l'écart favorable aux grands pools, pas une démonstration.
- **Aucune comparaison à un budget n'est faite ici.** La cible de latence de `docs/08` (p95 au plus
  égal à pgvector à l'échelle du projet pilote) se mesure sur le Mac mini en conteneur, par
  `MESURER-SUR-MAC-MINI` (P10) ; ailleurs, la latence est **indicative** (ADR-0129). Ces chiffres ne
  valident ni n'invalident la cible.
- **La case multi-segments reste ouverte** : la copie à 8 segments est prête dans le volume, mais
  aucune mesure ne l'exerce. C'est le premier point que la passe B doit reprendre, ou que le
  propriétaire doit déclarer couvert par la campagne native du 2026-10-27.

Ce que la mesure **ne** permet pas d'affirmer :

- le comportement d'un index multi-segments en conteneur (copie préparée, non mesurée) ;
- l'effet du nombre de segments sur le curseur `segment_of` ;
- la cause des écarts de +179 à +227 % sur les petits pools et de −30,5 % sur le pool complet ;
- la reproductibilité sur une machine au repos : la charge de l'hôte n'a pas été relevée.

## Campagne en conteneur sur le Mac mini (P10, ADR-0141) — 2026-11-07

- **Tâche** : `MESURER-SUR-MAC-MINI`, passe C. Commit
  `439d946bf28d63214e64aa7cb2e09e458f81a45d` plus le harnais `tools/bench/p10-macmini/`, aucun code
  de production modifié.
- **Machine** : Mac mini M1 (`Macmini9,1`), 8 cœurs, 16 Gio, macOS 26.5.2 ; **VM Docker mesurée
  8 vCPU, 10 418 937 856 o (9,703 GiB)**, page de l'hôte 16 384 o, page du conteneur 4 096 o.
- **Jeu de données** : volume `crible-p10-data` restauré. `decisions` : **3 589 776 vivants sur
  4 segments** ; `articles` : **2 476 715 vivants sur 1 segment**. Zéro passage mort.
- **Requêtes** : les 300 vecteurs `f32` de 768 composantes d'ADR-0077 (SHA-256
  `03cb2a2b3bb7951892179ee8d612b0970626f0f041fe6b3e18c2f0393452948b`), 8 fils de scan.
- **Configuration** : celle de l'index (`exact_threshold` 5000, N = 5000, k = 10). Aucun réglage
  n'est surchargé.

### Protocole

Le harnais est l'exemple `dense_latency` de l'image `crible-p10-harness:dev`, exécuté dans un
conteneur `--rm` au premier plan sur le volume restauré, index par index. `dense_latency` ouvre
l'index par `GenerationStore::open` (`crates/crible/examples/dense_latency.rs:140` ;
`crates/crible-store/src/generation.rs:840`), donc en **écriture** avec la reprise ; le complément
d'ADR-0141 l'autorise.

```sh
sh tools/bench/p10-macmini/run_pass_c.sh scan decisions <n>   # n = 1000, 2000, 5000
sh tools/bench/p10-macmini/run_pass_c.sh scan articles <n>
```

Chaque exécution vaut 300 requêtes × 3 passages = **900 échantillons par point**, sur les pools de
1 k, 10 k, 100 k et 1 M vivants, contigus et dispersés, puis sur le pool complet. Chaque point est
mesuré **deux fois** (fichiers `-main` et `-all`), soit 6 passages au total. Les percentiles sont au
rang le plus proche sur les durées brutes (ADR-0077, décision 4) ; `aggregate_pass_c.py` les
recalcule depuis les durées brutes et refuse un
désaccord avec le résumé du harnais.

Deux écarts sont déclarés :

- **Pas d'échauffement séparé** : le premier des trois passages est compté. L'écart entre les p50 des
  passages a une médiane de **3,8 %** et un maximum de **48,3 %** (1 k contigu d'`articles`, 0,129 à
  0,191 ms, soit 62 µs).
- **`--sizes all` n'a pas restreint la campagne** : les fichiers `-all` portent la même liste de
  tailles que les fichiers `-main`. Ils sont une seconde exécution du même protocole, pas une série
  « pool complet seul ». L'écart entre les deux exécutions est publié dans le tableau suivant.

### Résultats

Pool complet, 900 échantillons par point, en millisecondes :

| Index | Vivants | N | p50 | p95 | p99 |
|---|---:|---:|---:|---:|---:|
| `decisions` | 3 589 776 | 1000 | 33,900 | 41,971 | 44,458 |
| `decisions` | 3 589 776 | 2000 | 34,832 | 44,219 | 46,897 |
| `decisions` | 3 589 776 | 5000 | 39,750 | 47,535 | 49,530 |
| `articles` | 2 476 715 | 1000 | 22,293 | 31,620 | 32,415 |
| `articles` | 2 476 715 | 2000 | 25,553 | 32,756 | 33,632 |
| `articles` | 2 476 715 | 5000 | 27,536 | 35,896 | 36,511 |

**Écart entre `-main` et `-all`.** Ce sont deux exécutions du même protocole, pas deux passages
d'une même exécution. Sur le pool complet, en millisecondes :

| Index | N | `-main` p50 / p95 | `-all` p50 / p95 | Écart p50 | Écart p95 |
|---|---:|---:|---:|---:|---:|
| `decisions` | 1000 | 33,900 / 41,971 | 34,284 / 42,751 | +1,1 % | +1,9 % |
| `decisions` | 2000 | 34,832 / 44,219 | 35,228 / 43,341 | +1,1 % | −2,0 % |
| `decisions` | 5000 | 39,750 / 47,535 | 48,112 / 51,620 | **+21,0 %** | **+8,6 %** |
| `articles` | 1000 | 22,293 / 31,620 | 21,254 / 31,431 | −4,7 % | −0,6 % |
| `articles` | 2000 | 25,553 / 32,756 | 24,235 / 32,712 | −5,2 % | −0,1 % |
| `articles` | 5000 | 27,536 / 35,896 | 28,397 / 35,832 | +3,1 % | −0,2 % |

Le tableau des résultats retient **`-main`** comme série principale, parce que c'est l'invocation du
protocole principal. `-all` est la seconde exécution de contrôle ; elle est publiée sans servir à
choisir la valeur la plus basse. L'écart atteint **+21,0 % p50 et +8,6 % p95** sur `decisions` à N = 5000. La dispersion
de **3,8 %** ne porte que sur les passages d'une même exécution : elle ne couvre donc pas cet écart
entre exécutions. La mesure ne sépare pas la cause de l'écart.

Pools construits à N = 1000, en millisecondes :

| Index | Pool | Forme | Plan | p50 | p95 | p99 |
|---|---:|---|---|---:|---:|---:|
| `decisions` | 1 000 | contigu | exact | 0,130 | 0,276 | 0,321 |
| `decisions` | 1 000 | dispersé | exact | 0,137 | 0,279 | 0,357 |
| `decisions` | 10 000 | contigu | binaire | 0,625 | 0,704 | 0,753 |
| `decisions` | 10 000 | dispersé | binaire | 0,638 | 0,949 | 1,775 |
| `decisions` | 100 000 | contigu | binaire | 2,027 | 2,216 | 2,388 |
| `decisions` | 100 000 | dispersé | binaire | 2,624 | 2,854 | 3,050 |
| `decisions` | 1 000 000 | contigu | binaire | 11,175 | 13,524 | 13,831 |
| `decisions` | 1 000 000 | dispersé | binaire | 13,535 | 14,266 | 14,952 |
| `articles` | 1 000 | contigu | exact | 0,139 | 0,379 | 0,643 |
| `articles` | 1 000 | dispersé | exact | 0,159 | 0,308 | 0,360 |
| `articles` | 10 000 | contigu | binaire | 0,629 | 0,722 | 0,787 |
| `articles` | 10 000 | dispersé | binaire | 0,646 | 0,728 | 0,787 |
| `articles` | 100 000 | contigu | binaire | 1,966 | 2,176 | 2,328 |
| `articles` | 100 000 | dispersé | binaire | 2,592 | 2,833 | 3,036 |
| `articles` | 1 000 000 | contigu | binaire | 10,870 | 13,517 | 13,629 |
| `articles` | 1 000 000 | dispersé | binaire | 11,975 | 13,982 | 14,284 |

Les pools de 1 000 passages passent par le plan **exact**, à cause de `exact_threshold = 5000` : ils
ne mesurent pas le scan binaire. Les quatre segments de `decisions` sont parcourus par le même scan ;
la campagne exerce donc enfin un index multi-segments en conteneur, mais ne décompose pas le coût du
curseur `segment_of` par segment.

**Le point à 7,74 M vivants est absent.** Aucun index restauré ne l'atteint : le plus grand,
`decisions`, a 3 589 776 vivants. Le point n'est pas remplacé par une population voisine et aucune
extrapolation n'est faite.

### Conclusion

- **Les grands pools restent dans l'ordre de grandeur attendu.** À N = 5000, le pool complet de
  3,59 M vaut **39,750 ms p50 et 47,535 ms p95** ; `articles` (2,48 M) vaut 27,536 et 35,896 ms.
  Le budget de `docs/03-recherche.md` (20 à 80 ms pour 7,74 M) n'est pas dépassé, mais il porte sur
  une population plus grande : ces chiffres ne prouvent pas le point à 8,58 M.
- **Le coût de N est visible sur le pool complet** : de N = 1000 à N = 5000, le p50 passe de 33,9 à
  39,8 ms sur `decisions` (+17,3 %) et de 22,3 à 27,5 ms sur `articles` (+23,5 %).
- **La dispersion entre passages est concentrée sur les petits pools.** La médiane de 3,8 % couvre
  les grands pools ; le maximum de 48,3 % vaut 62 µs sur un scan de 0,13 ms.

Ce que la mesure **ne** permet pas d'affirmer :

- la latence du scan à 8,58 M passages ;
- le coût propre du curseur multi-segments : `decisions` mêle quatre segments et un pool plus grand ;
- la reproductibilité sur une machine au repos : aucun relevé de charge CPU concurrente n'a été pris
  pendant les séries.
