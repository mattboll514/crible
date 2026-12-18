# MES-19 — Image CUDA et reranker sur le DGX Spark

Campagne de la version 1.2.0 (ADR-0162 à ADR-0166) : ce que le GPU du DGX Spark apporte à
l'encodage des passages, et ce que le reranker LightOn-rerank-PW coûte en latence et apporte en
qualité, sur un extrait du projet pilote. Les chiffres viennent d'un seul passage de chaque série, sur
une machine partagée avec la production du projet client : ce sont des ordres de grandeur fiables, pas des
seuils au pourcent près.

## Campagne du 2026-12-15

- **Tâche** : `MESURER-MES-19` (1.2.0).
- **Commit** : l'image `crible-dev-cuda:dev` est construite sur le Spark le 2026-12-15 à 00:28
  depuis les sources de `bdb7f4d` (RECHERCHE-RERANK). Le correctif `e5e2e23`
  (CORRIGER-TIMING-RERANK, `debug.timings_ms.rerank`) vient après : il ne change que l'affichage de
  `debug`, pas les latences mesurées ici, qui sont des allers-retours du client. Le harnais est
  `tools/bench/mes19/`.
- **Machine** : DGX Spark, puce NVIDIA GB10 (capacité de calcul 12.1), 20 cœurs Arm, 121 Gio de
  mémoire unifiée partagée entre le processeur et le GPU, pilote 580.196.07, CUDA 13.0, noyau
  `7.0.0-1027-nvidia`, Docker 29.6.2. **La machine sert la production du projet client pendant la mesure** :
  vLLM y tient 56,5 Gio de mémoire GPU, deux autres processus 9,6 et 0,8 Gio. Avant chaque série,
  l'utilisation du GPU était à 0 % et le LLM du projet client sous 4 % de processeur ; aucune série n'a été
  lancée pendant une charge visible, mais rien n'empêchait une requête du projet client d'arriver pendant
  une série.
- **Images** :
  - processeur : `ghcr.io/mattboll514/crible:1.1.0` (ONNX Runtime 1.31.0 CPU), lancée avec
    `--cpus 16 --memory 16g` ;
  - CUDA : `crible-dev-cuda:dev` (`docker/Dockerfile.cuda`, base `nvidia/cuda:13.0.2-runtime-ubuntu24.04`,
    ONNX Runtime 1.31.0 et CUDA Plugin EP 0.3.0), lancée avec `--gpus all --memory 24g`,
    `[encoder].device = "cuda"`.
- **Modèles** :
  - encodeur : mDenseOn ONNX fp32, le même dossier pour les deux images ;
  - rerankers : `lightonai/LightOn-rerank-PW-0.8B` et `lightonai/LightOn-rerank-PW-2B`
    (révision `c5333533d5ebea2142490d5eacd42f0c8363c808`), exportés en fp16 par
    `tools/export_reranker.py`.
- **Données** : l'extrait `data/mes19`, produit par `tools/bench/mes19/prepare_mes19.py` depuis
  l'échantillon du projet pilote (`data/pilot-sample`) et seul envoyé sur le Spark. Chaque index
  contient les documents attendus par ses questions, puis des documents de bruit tirés dans un ordre
  fixe jusqu'à son budget de passages :

  | Index | Documents | Passages | Questions |
  |---|---|---|---|
  | `decisions` | 8 109 | 20 000 | 115 |
  | `dole` | 2 300 | 5 000 | 8 |
  | `jorf` | 3 716 | 5 000 | 8 |
  | `sarde` | 4 975 | 5 000 | 6 |
  | `titres` | 5 000 | 5 000 | 8 |
  | `bench` (comparaison) | 840 | 2 000 | — |

  Les 145 questions sont celles de l'échantillon du projet pilote ; chacune attend **un seul**
  document. Le rappel@k vaut donc ici « le document attendu est dans les k premiers ».
- **Configuration de recherche** : `k` = 10, `query_cache_entries = 0` (pas de cache de requêtes),
  **`default_timeout_ms = 30000`** (voir « Délai » plus bas), le reste par défaut.

## 1. Encodage

### Modèle seul (`encode_bench.py`)

Le même lot de 2 000 passages de `decisions` (808 586 jetons, médiane 261, maximum 1 044), découpé
comme le fait Crible (paquets de 32 textes et 16 384 jetons au plus, 79 paquets), passé à
ONNX Runtime 1.31.0 en Python dans un conteneur du Spark. Les séries processeur ont 16 cœurs.

| Série | Durée (s) | Passages/s | ms/passage | ms/jeton | Fidélité à fp32 |
|---|---|---|---|---|---|
| GPU fp32 | 56,5 | **35,4** | 28,2 | 0,070 | — |
| GPU fp16 | 29,5 | **67,9** | 14,7 | 0,036 | cosinus min 0,99977, moyen 0,99998 ; aucun sous 0,999 |
| Processeur fp32, par paquets | 455,3 | 4,39 | 227,7 | 0,563 | — |
| Processeur int8 (quantification dynamique) | 274,0 | 7,30 | 137,0 | 0,339 | cosinus min 0,814, moyen 0,904 ; les 2 000 sous 0,999 |
| Processeur fp32, texte par texte | 686,5 | 2,91 | 343,3 | 0,849 | — |

- Le GPU en fp32 encode **8,1 fois** plus vite que le processeur en fp32 par paquets, et **12 fois**
  plus vite que le texte par texte, qui est le régime de l'image 1.1.0 (262 ms par passage mesurés
  par le projet client).
- **fp16 sur GPU double encore le débit (15,5 fois le processeur) sans perte mesurable** : un
  cosinus minimal de 0,99977 avec fp32. C'est le candidat naturel d'une suite, mais il demande un
  export fp16 de l'encodeur et sa propre décision : ADR-0163 (décisions 4 et 5) garde fp32 comme seule précision des passages et ne fait que mesurer fp16. Le cosinus minimal mesuré ici dépasse la cible de fidélité de MES-04 (0,99).
- **int8 sur processeur n'est pas utilisable** : un cosinus moyen de 0,90 seulement avec fp32.
  Une quantification dynamique naïve ne suffit pas pour mDenseOn.

### Par le serveur (ingestion en ligne)

Le lot `bench` (840 documents, 2 000 passages, sans vecteurs) envoyé à `POST
/v1/indexes/bench/documents?wait=true`, l'encodage fait par le serveur :

| Image | Durée du job | Passages/s | Dont recette (`validation_ms`) | Mémoire de l'hôte en charge |
|---|---|---|---|---|
| 1.1.0, processeur, 16 cœurs | 769 s (12 min 49 s) | **2,60** | 80,1 s | 1,94 à 2,01 Gio, 16 cœurs pleins |
| 1.2.0, CUDA | 64,4 s | **31,1** | 5,9 s | 1,7 Gio, 1 cœur |

**L'image CUDA ingère 12 fois plus vite.** Sur l'ensemble des cinq index (40 000 passages), le
débit dépend de la longueur des passages :

| Index | Passages | Durée (s) | Passages/s |
|---|---|---|---|
| `decisions` | 20 000 | 658,4 | 30,4 |
| `dole` | 5 000 | 257,4 | 19,4 |
| `jorf` | 5 000 | 150,2 | 33,3 |
| `sarde` | 5 000 | 37,9 | 131,9 |
| `titres` | 5 000 | 14,3 | 350,6 |

Les 40 000 passages sont chargés en 18 min 38 s. Le processeur de l'image 1.1.0 aurait demandé, au
débit mesuré sur `bench`, environ 2 h 08 pour les seuls 20 000 passages de `decisions`, et 4 h 16 pour les 40 000.

## 2. Latence de la recherche

Latence aller-retour du client (`crible eval --url`, `latency_basis = client_round_trip`), sur le
Spark, une passe de chauffe puis une passe comptée. `decisions` porte 115 questions ; les autres
index en portent 6 à 8, leurs centiles sont donc indicatifs.

### Sans reranker (image CUDA, requête encodée sur le GPU)

| Mode | p50 `decisions` (ms) | p95 `decisions` (ms) | p50 des autres index (ms) |
|---|---|---|---|
| dense | 11,1 | 13,2 | 17 à 23 |
| lexical | 2,0 | 2,9 | 1,2 à 1,9 |
| hybride | 12,2 | 13,6 | 17 à 21 |

### Avec PW-0.8B

| N reclassés | Mode | p50 `decisions` (ms) | p95 `decisions` (ms) | p50 des autres index (ms) |
|---|---|---|---|---|
| 20 | dense | 636 | 747 | 264 à 651 |
| 20 | lexical | 627 | 737 | 246 à 602 |
| 20 | hybride | 639 | 740 | 275 à 548 |
| 50 | dense | 1 365 | 1 957 | 647 à 1 658 |
| 50 | lexical | 1 481 | 1 997 | 502 à 1 495 |
| 50 | hybride | 1 394 | 1 944 | 561 à 1 598 |
| 100 | dense | 2 594 | 3 550 | 1 111 à 2 648 |
| 100 | lexical | 2 844 | 3 898 | 1 014 à 2 950 |
| 100 | hybride | 2 679 | 3 595 | 1 121 à 2 855 |

- Le reclassement coûte **26 à 31 ms par candidat** sur `decisions` (passages longs, coupés à
  512 jetons), et 11 à 13 ms sur `titres` (passages courts). Il domine la latence dès N = 20 : la
  recherche elle-même pèse moins de 15 ms.
- Le mode ne change presque rien : le coût est celui des N passages à lire et à juger.

### Avec PW-2B

| N reclassés | Mode | p50 `decisions` (ms) | p95 `decisions` (ms) | p50 des autres index (ms) |
|---|---|---|---|---|
| 20 | dense | 862 | 1 507 | 397 à 860 |
| 20 | lexical | 860 | 1 548 | 376 à 1 069 |
| 20 | hybride | 864 | 1 500 | 392 à 1 012 |
| 50 | dense | 2 494 | 3 144 | 1 203 à 2 341 |
| 50 | lexical | 2 344 | 3 042 | 1 039 à 2 593 |
| 50 | hybride | 2 489 | 3 107 | 1 046 à 2 518 |

PW-2B coûte 1,4 fois PW-0.8B au p50 avec N = 20 et 1,8 fois avec N = 50, et son p95 est deux fois
plus haut. **La série N = 100 de PW-2B n'a pas été mesurée** : le propriétaire l'a arrêtée le
2026-12-15 à 06:10, après les résultats de N = 20 et 50, et a retenu PW-0.8B.

### Délai

Le banc a relevé `[limits].default_timeout_ms` à 30 000 ms. **Avec le défaut de 2 000 ms, une
recherche reclassée sur 50 candidats dépasse le délai au p95 sur `decisions`, et sur 100 candidats
dès le p50 : elle rendrait `504 timeout`.** Un client qui demande `rerank` doit donc passer un
`timeout_ms` adapté, ou l'instance relever son défaut (point « à surveiller » d'ADR-0165).

## 3. Qualité

Moyennes sur les 145 questions des cinq index (115 de `decisions`). Le rappel@5 et le MRR@10 sont
recalculés depuis l'ordre des `doc_ids` rendus par `crible eval` (`summarize.py`).

### PW-0.8B

| Mode | N | Rappel@5 | Rappel@10 | MRR@10 |
|---|---|---|---|---|
| dense | — | 0,779 | 0,834 | 0,711 |
| dense | 20 | 0,848 | 0,876 | 0,739 |
| dense | 50 | 0,862 | 0,903 | 0,745 |
| dense | 100 | 0,897 | 0,917 | 0,757 |
| lexical | — | 0,862 | 0,917 | **0,818** |
| lexical | 20 | 0,890 | 0,938 | 0,754 |
| lexical | 50 | 0,903 | 0,938 | 0,740 |
| lexical | 100 | 0,897 | 0,938 | 0,734 |
| hybride | — | 0,848 | 0,903 | 0,769 |
| hybride | 20 | 0,890 | 0,931 | 0,766 |
| hybride | 50 | 0,910 | 0,938 | 0,751 |
| hybride | 100 | 0,903 | 0,945 | 0,747 |

Le détail question par question, pour savoir si le reclassement fait monter le document attendu
dans les 10 premiers, ou à la première place (`decisions` et les quatre petits index ensemble,
145 questions) :

| Mode | N | Entrées dans le top 10 | Sorties du top 10 | Arrivées en tête | Pertes de la tête |
|---|---|---|---|---|---|
| dense | 20 | 7 | 1 | 15 | 13 |
| dense | 50 | 12 | 2 | 17 | 16 |
| dense | 100 | 16 | 4 | 18 | 17 |
| lexical | 20 | 4 | 1 | 7 | 24 |
| lexical | 50 | 7 | 4 | 6 | 26 |
| lexical | 100 | 8 | 5 | 6 | 27 |
| hybride | 20 | 6 | 2 | 12 | 16 |
| hybride | 50 | 10 | 5 | 11 | 18 |
| hybride | 100 | 11 | 5 | 11 | 19 |

Lecture :

- **Le reranker augmente le rappel dans les trois modes.** Le gain est le plus fort en dense : le
  rappel@10 passe de 0,834 à 0,903 avec N = 50 (12 entrées dans le top 10 contre 2 sorties), et le
  rappel@5 de 0,779 à 0,862.
- **Il dégrade la première place en lexical** : le MRR@10 baisse de 0,818 à 0,740 avec N = 50, et
  le reclassement fait perdre la tête à 26 questions pour 6 gagnées. La recherche lexicale trouve
  souvent la décision exacte dont la question reprend les mots ; le reranker, qui juge la
  pertinence générale, place devant elle d'autres décisions sur le même sujet. Les questions de
  l'échantillon n'attendent qu'un document, si bien que ces décisions voisines comptent comme des
  erreurs même quand elles répondent à la question.
- En hybride, le rappel@10 passe de 0,903 à 0,938 (N = 50) et le MRR baisse légèrement (0,769 à
  0,751).
- Au-delà de N = 50, le gain est faible (au plus +0,014 de rappel@10) pour une latence presque
  doublée.

### PW-2B

| Mode | N | Rappel@5 | Rappel@10 | MRR@10 | Entrées / sorties du top 10 | Arrivées en tête / pertes |
|---|---|---|---|---|---|---|
| dense | 20 | 0,841 | 0,876 | 0,743 | 7 / 1 | 13 / 12 |
| dense | 50 | 0,862 | 0,903 | 0,746 | 12 / 2 | 12 / 12 |
| lexical | 20 | 0,876 | 0,931 | 0,768 | 3 / 1 | 6 / 21 |
| lexical | 50 | 0,890 | 0,931 | 0,762 | 6 / 4 | 5 / 22 |
| hybride | 20 | 0,897 | 0,945 | 0,768 | 6 / 0 | 9 / 14 |
| hybride | 50 | 0,883 | 0,938 | 0,759 | 7 / 2 | 9 / 16 |

Les deux colonnes de droite comparent à la recherche sans reranker, comme pour PW-0.8B.

- **PW-2B n'apporte pas de rappel de plus que PW-0.8B** : à N = 50, le rappel@10 est le même en
  dense (0,903) et en hybride (0,938), et un peu plus bas en lexical (0,931 contre 0,938).
- Il abîme un peu moins la première place en lexical (MRR@10 0,762 contre 0,740 à N = 50), sans la
  rendre : le MRR sans reranker vaut 0,818.
- Sur 145 questions, des écarts de 0,01 représentent une ou deux questions : ils ne départagent pas
  les deux modèles. Le coût, lui, double.

## 4. Mémoire

Le GB10 partage une seule mémoire entre le processeur et le GPU : `nvidia-smi` ne donne pas de total
par appareil. La mémoire GPU est lue par processus, pour les processus du conteneur, toutes les
5 s (`sample_memory.sh`) ; la mémoire de l'hôte est celle de `docker stats`.

| Instance et phase | Mémoire GPU (Mio) | Mémoire de l'hôte |
|---|---|---|
| 1.1.0 processeur, ingestion de `bench` | — | 1,94 Gio (médiane), 2,01 Gio (max) |
| 1.2.0 CUDA + PW-0.8B, démarrage (avant chauffe) | 4 284 | 1,1 Gio |
| 1.2.0 CUDA + PW-0.8B, au repos après chauffe | 14 830 | 3,7 Gio |
| ingestion des cinq index | 12 748 à 12 756 | 2,4 Gio (médiane), 3,0 Gio (max) |
| au repos, index chargés | 12 756 | 2,7 Gio |
| recherche sans reranker | 12 756 | 2,8 Gio |
| recherche avec reranker, N = 20 à 100 | 14 830 | 3,4 à 3,7 Gio (médiane), 4,0 Gio (max) |
| 1.2.0 CUDA + PW-2B, au repos après chauffe | 7 878 | 1,5 Gio |
| 1.2.0 CUDA + PW-2B, recherche avec reranker, N = 20 et 50 | 9 952 | 1,8 à 2,0 Gio (médiane), 2,2 Gio (max) |

- **L'instance CUDA avec PW-0.8B tient environ 15 Gio de mémoire GPU et 4 Gio de mémoire d'hôte en
  charge**, contre 2 Gio d'hôte pour l'image 1.1.0. Sur le Spark, les deux se prennent dans la même
  mémoire de 121 Gio, dont vLLM tient déjà 56,5 Gio.
- L'instance PW-2B tient **moins** de mémoire GPU que l'instance PW-0.8B parce qu'elle n'a rien
  ingéré : les index étaient déjà chargés. Les 12,7 Gio relevés pendant l'ingestion sont sans
  doute surtout ceux de l'arène de l'encodeur, qui grandit avec les paquets de passages longs et ne
  se rend pas ; la mesure ne sépare pas l'encodeur du reranker dans un même processus.
  Une instance qui ingère et reclasse doit donc compter environ 15 Gio avec PW-0.8B.
- Les arènes d'ONNX Runtime (`kSameAsRequested`) gardent ce qu'elles ont pris : la valeur ne
  redescend pas entre deux séries. La baisse de 14 830 à 12 748 Mio entre la chauffe et
  l'ingestion n'est pas expliquée ; elle est notée telle que mesurée.

## Conclusions

1. **L'image CUDA tient sa promesse à l'encodage** : 12 fois le débit d'ingestion de l'image 1.1.0
   sur 16 cœurs, pour 1 cœur de processeur. Un index de 20 000 passages longs se charge en 11 min au
   lieu de deux heures.
2. **Le reranker relève le rappel**, surtout en dense : +0,07 de rappel@10 à N = 50 avec PW-0.8B.
   En hybride, le gain est de +0,035.
3. **En lexical, il dégrade la première place** sur ces questions, qui n'attendent qu'un document :
   le MRR@10 baisse de 0,818 à 0,740. Le reclassement n'est donc pas un réglage à mettre partout :
   il sert une recherche qui cherche des documents pertinents, pas une recherche qui retrouve un
   document précis par ses mots.
4. **N = 20 à 50 est la plage utile.** Au-delà, le rappel ne bouge presque plus et la latence double.
   Le coût est de 26 à 31 ms par candidat sur des passages longs : 0,6 s pour N = 20 et 1,4 s pour
   N = 50 au p50.
5. **PW-0.8B reste le modèle par défaut** (ADR-0164, décision 1) : PW-2B coûte presque deux fois
   plus pour le même rappel. Décision du propriétaire du 2026-12-15.
6. **Le délai par défaut de 2 000 ms est trop court pour reclasser plus de 50 candidats.** Un client
   qui reclasse passe son propre `timeout_ms`.
7. **fp16 sur GPU doublerait encore l'encodage**, avec une fidélité de 0,9998 au fp32. C'est une
   piste pour une version suivante, qui demande son ADR. int8 sur processeur est écarté.

## Reproduire

Sur une machine qui a l'échantillon du projet pilote :

```bash
cd tools && uv run --no-sync python bench/mes19/prepare_mes19.py \
    --sample ../data/pilot-sample --out ../data/mes19
```

Puis, sur le Spark, dans un dossier jetable : construire l'image CUDA (`docker/README.md`,
« Image CUDA »), exporter les rerankers avec `tools/export_reranker.py`, lancer
`encode_bench.py`, `load_indexes.py`, `sample_memory.sh` et `run_eval.sh`, et résumer avec
`summarize.py --json`. Les sorties brutes sont résumées dans
`MES-19-image-cuda-et-reranker.2026-12-15.json`.
