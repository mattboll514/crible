# 03 — Recherche

## Le pipeline d'une requête

| # | Étape | Ce qu'elle fait | Clé de temps (debug + analytics) |
|---|---|---|---|
| 1 | Validation | Analyse la requête, valide le filtre contre le schéma | `validate` |
| 2 | Encodage | Encode la requête en ONNX fp32, avec un cache LRU en RAM | `encode` |
| 3 | Pool | Calcule filtre ∧ vivants, sous forme de bitmap | `filter` |
| 4 | Branche dense | Choisit une stratégie et sort ses candidats (voir plus bas) | `dense` |
| 5 | Branche lexicale | BM25 tantivy limité au pool, en parallèle de l'étape 4 | `lexical` |
| 6 | Fusion | RRF ou `relative_score` (mode `hybrid`) | `fusion` |
| 7 | Regroupement | `group_by` et `dedup` | `group` |
| 8 | Payload | Lit les champs et le texte des k résultats dans SQLite ; si la ligne `documents` est absente (document supprimé depuis le snapshot), rend le texte et les champs de passage seuls, sans erreur (ADR-0043). S'appuie sur les lecteurs de segments et le pool de charges utiles déjà ouverts et publiés avec la génération : aucune ouverture n'a lieu sur le chemin d'une requête (ADR-0126) | `fetch` |
| — | Total | — | `total` |

Les étapes ne s'exécutent que si le mode les demande : `dense`, `lexical` ou `hybrid`. Le cache d'encodage reste en RAM et n'est jamais persisté.

Le total part de la prise du jeton de concurrence et couvre le dispatch de la recherche sur la tâche bloquante : ces deux coûts n'ont pas de clé propre parmi les neuf étapes, donc `total` dépasse légèrement la somme du chemin critique. Ce résidu reste très inférieur à la tolérance de 10 % du test de cohérence, dont les corpus sont dimensionnés pour que les étapes mesurées dominent (ADR-0109, décision 2 ; ADR-0119, décision 6).

## Filtres → pool

La grammaire est décrite dans `05-api.md`. Côté structures de données :

| Type de champ | Structure en RAM | Opérateurs |
|---|---|---|
| `keyword` | une bitmap par valeur + une bitmap « présent » | `eq`, `ne`, `in`, `nin`, `exists` |
| `bool` | deux bitmaps + « présent » | `eq`, `exists` |
| `integer`, `float`, `date` | une colonne de valeurs indexée par iid (`i64`, `f64`, `i32` en jours), avec une sentinelle pour null, + une bitmap « présent » | `eq`, `ne`, `lt`, `lte`, `gt`, `gte`, `in`, `exists` |

Évaluation :
- **Nœud ET** : on évalue d'abord les clauses en bitmap, de la plus sélective à la moins sélective. Les clauses d'intervalle se calculent ensuite en ne parcourant que le résultat intermédiaire.
- **Nœud OU** : union des enfants. **NON** : vivants privés de l'enfant.
- **Valeurs nulles** (ADR-0035) : les comparaisons ne sont jamais satisfaites par un null. `ne` et `nin` se calculent en `présent ∩ ¬bitmap(...)`, jamais comme le complément sur les vivants. `exists: true` vaut « présent et non null » ; `exists: false` vaut « absent ou null ». **NON** reste le complément sur les vivants, nulls compris.
- **Résultat final** : on fait l'intersection avec les vivants, et on obtient la taille exacte du pool.
- **Route de facettes** : `POST /v1/indexes/{index}/facets` réutilise ce même pool, sans branche dense ni lexicale, et ses comptes sont exacts : `count.passages` est la taille du pool, et le compte de chaque valeur d'un champ est l'intersection de sa bitmap avec ce pool. Le compte de documents distincts parcourt les iid du pool et marque leurs ordinaux de document dans une bitmap, sans lecture SQLite par iid (ADR-0154, décisions 5 et 6).
- **Niveau des champs** : tous les champs sont matérialisés au niveau du passage ; un passage hérite des champs de son document.
- **Coût** : une clause d'intervalle sans autre clause parcourt toute la colonne (MES-14).

## Branche dense

Les vecteurs sont normalisés, donc **score = produit scalaire = cosinus**.

Choix de la stratégie :

| Condition | Stratégie |
|---|---|
| taille du pool ≤ `exact_threshold` | **EXACT** : produit scalaire fp16 sur tout le pool |
| sinon | **BINARY** : scan de Hamming sur le pool → top-N → rescoring fp16 → tri |
| `exact: true` dans la requête | **EXACT** sur tout le pool, quelle que soit sa taille (référence pour l'éval et le debug) |

Détails :
- **Code binaire** : le bit i vaut 1 si x_i > 0 (ADR-0004). Les requêtes sont codées de la même façon. La distance de Hamming est le popcount du XOR sur des mots `u64`. Un centrage préalable est à étudier (MES-12) ; son protocole de mesure — variante principale, contrôle du harnais, absence de changement du format — est fixé par ADR-0076, et son adoption par défaut demanderait un ADR qui remplace ADR-0069, décision 6.
- **Parallélisme** : le pool est découpé en tranches contiguës d'iid, une par thread rayon. Chaque thread garde son propre tas, puis les tas sont fusionnés.
- **Parcours du scan** : le scan binaire n'a qu'un parcours, **clairsemé**, sur l'itérateur trié de la bitmap du pool (ADR-0081) ; la mise en œuvre est faite (`UNIFIER-PARCOURS-SCAN`, fusionnée en `1b1f283`) et le curseur de segment d'ADR-0082 supprime la recherche binaire par iid quand la table des segments compte plusieurs entrées.
- **Sortie** : les `candidates_per_branch` meilleurs, avec leur cosinus. Ce nombre est augmenté quand il faut regrouper (voir plus bas) ; la règle est calculée par la couche de recherche partagée, pas par la CLI (ADR-0075).
- **Nom de la stratégie** : elle vaut `"exact"` ou `"binary"` dans le plan de debug (ADR-0074). `search.scan: none` donne `"exact"`, comme `exact: true` et comme un pool de taille inférieure ou égale au seuil.
- **Rangement physique** : à la compaction, les passages sont triés selon `cluster_by`. Un filtre sur ce champ parcourt alors une zone mémoire contiguë.

Réglages de précision :

| Réglage | Statut | Défaut |
|---|---|---|
| `reference_precision` (`fp16` ou `fp32`) | figé à la création | `fp16` |
| `search.scan` (`binary` ou `none` = toujours exact) | réglable | `binary` |
| `search.rescore_candidates` (N) | réglable | `5000` par défaut (ADR-0078) |
| `search.exact_threshold` | réglable | égal à N à la création de l'index, puis **matérialisé** (ADR-0074) |
| `query_precision` (`[encoder].query_precision` : `int8` ou `fp32`) | réglable | `fp32` (ADR-0052) |

`exact_threshold` et `rescore_candidates` sont deux leviers distincts (ADR-0074). Le seuil accepte tout entier de `0` à `u32::MAX`, sans autre borne et sans nouvelle erreur : `0` ne fait passer par EXACT qu'un pool vide, sauf `exact: true` ; `u32::MAX` fait toujours passer par EXACT. Un pool de taille **égale** au seuil passe par EXACT. La clé est **optionnelle** à la création de l'index : absente, elle prend la valeur de `rescore_candidates` à ce moment, et cette valeur est écrite dans la configuration stockée, puis relue comme une valeur explicite ; un `PATCH` de `rescore_candidates` ne la déplace pas.

Sous BINARY, quand `k` (le nombre de résultats demandés par la branche dense, soit `candidates_per_branch` quand la requête regroupe ; ADR-0074, ADR-0075) dépasse N, le scan garde `max(N, k)` candidats, tous rescorés, et le plan expose ce nombre effectif. Aucune erreur n'est rendue et il n'y a pas de repli sur EXACT.

`query_precision` règle la précision d'encodage des requêtes. Le défaut est `fp32` : la session fp32 (plus d'1 Gio) est résidente dès la première requête, et la chaîne d'encodage est fidèle au modèle PyTorch à 1e-12 près (MES-04). `int8` reste une valeur acceptée, pour les comparaisons (MES-04), le repli et le diagnostic ; l'INT8 ne conserve que 79,2 % du top-10 exact du fp32, il n'est donc pas un mode de production (ADR-0052). Le cache LRU des requêtes est borné par `[limits].query_cache_entries`, 1 024 entrées par instance, et n'est jamais persisté.

Si le rappel du binaire est insuffisant, plusieurs leviers, dans cet ordre :
1. augmenter N ;
2. passer au scoring asymétrique (requête en flottants contre documents en ±1) ;
3. scanner en int8 (hors v1).

## Branche lexicale (tantivy)

- **Un index tantivy par époque.** Chaque document tantivy est un passage, avec deux champs : `iid` (`u64`, en fast field et indexé) et `text` (analysé, non stocké).
- **Le texte indexé est l'entrée encodeur**, c'est-à-dire exactement le texte de la branche dense. Il contient donc le gabarit, par exemple « Code civil, article 1240 ».
- **Chaîne d'analyse**, choisie par index avec `lexical.language` :
  - `lexical.language` prend ses valeurs dans une table figée de dix-huit codes ISO 639-1, en **minuscules**, sans normalisation : `ar`, `da`, `de`, `el`, `en`, `es`, `fi`, `fr`, `hu`, `it`, `nl`, `no`, `pt`, `ro`, `ru`, `sv`, `ta`, `tr` (table d'ADR-0086, avec le stemmer et la liste de mots vides de chaque langue). Toute autre valeur est refusée en `invalid_request` (400) à la validation de la configuration ;
  - `SimpleTokenizer`, puis `RemoveLongFilter(40)`, `LowerCaser` et `AsciiFoldingFilter` ;
  - `StopWordFilter(langue)`, puis `Stemmer(langue)`. `StopWordFilter` est **absent** pour `ar`, `el`, `ro`, `ta` et `tr`, les cinq langues sans liste de mots vides : ces langues reçoivent les mêmes jetons qu'une chaîne sans filtre de mots vides (ADR-0086) ;
  - **jeton canonique d'identifiant**, derrière le réglage `lexical.identifiers` (ADR-0148). Quand il vaut `"v1"`, un `Tokenizer` maison — enveloppe de `SimpleTokenizer`, enregistré sous le même nom — **ajoute** aux morceaux de 1.0 le jeton canonique de l'identifiant reconnu, sans en retirer aucun et sans déplacer les positions des morceaux. Deux formes sont reconnues, à une frontière de mot : l'article, une lettre puis au plus un point et au plus une espace blanche puis des chiffres et des groupes `-\d+` (`L. 1132-1` et `L1132-1` donnent tous deux `l1132-1`), et le numéro d'au moins deux groupes (`10-13.625` donne `10-13-625`). Le canonique traverse ensuite les mêmes filtres, `LowerCaser` et `AsciiFoldingFilter` compris : il est normalisé une seule fois, donc l'index et la requête ne peuvent pas diverger. Un identifiant déjà collé et déjà unique (`L1132`, `SANP0422530D`, `1240`) n'ajoute aucun jeton. Le domaine est **fermé** : l'étendre (ECLI, décimales, milliers) est une valeur nouvelle, donc un ADR.

  Le traitement des élisions (l', d', qu') reste celui mesuré par MES-11 : aucun filtre d'élision n'est ajouté, et aucune valeur de configuration ne lui est créée (décision d'ADR-0094, reprise par ADR-0148).
- **Positions désactivées par défaut** (`lexical.positions`). Les requêtes de phrase viendront plus tard. La chaîne d'analyse — le code de langue, la valeur de `lexical.positions` et celle de `lexical.identifiers` — est enregistrée dans la charge utile du commit tantivy, à côté de la génération, et comparée à celle d'`index.json` à l'ouverture : une chaîne différente fait reconstruire l'index lexical en écriture, et refuser la branche en lecture seule (ADR-0106, ADR-0148). La charge utile est en **version 3** et nomme toujours les trois champs ; une charge utile de version 1 ou 2 se lit **champ par champ**, un champ absent valant la valeur 1.0 de ce champ, donc `identifiers` à `"none"` : un index 1.0 n'est jamais reconstruit, et un index où le réglage vaut `"v1"` l'est toujours (ADR-0148, décision 7).
- **Requête** : la requête passe par la même analyse et forme un sac de termes (OU), noté en BM25.
  - Le collecteur lit le fast field `iid` et ne garde un document que s'il est dans la bitmap du pool. Il remplit un tas de taille k.
  - Avec ce collecteur, l'élagage block-WAND ne s'applique probablement pas (à mesurer, MES-06).
- **Suppressions** : elles sont aussi faites dans tantivy, mais la bitmap des vivants reste l'autorité.
- **Lexical à jour pour une génération `G`** (ADR-0088) : un commit tantivy de charge utile `Gt` existe et **M ≤ Gt ≤ G**, où M vaut `meta.passage_change_generation`, la dernière génération qui a créé ou fait mourir un passage (`0` sinon). La charge utile seule ne suffit pas : `Gt < G` est légitime dès que le texte n'a pas bougé depuis `Gt`, et le lecteur rend alors exactement ce qu'un lecteur de `G` rendrait. **Un patch de métadonnées ne rend donc pas la branche indisponible** : après un patch, `Gt = G-1` et `M ≤ Gt`, le lecteur reste présent.
- **Reconstruction** depuis le texte SQLite : compaction, reprise après incident, changement d'analyseur (le changement de réglage lance un job de reconstruction, et une chaîne enregistrée différente de celle d'`index.json` est reconstruite à l'ouverture en écriture, ADR-0106 ; la liste des cas de reconstruction ne change pas, la comparaison de chaîne couvrant `lexical.identifiers`, ADR-0148), et, à l'ouverture en **écriture**, **charge utile ou dossier `lexical/` illisible** (charge utile non décimale, `meta.json` ou segment que tantivy n'ouvre pas, `M > G`) : l'état est indécidable et se reconstruit comme un dossier absent, avec une ligne de journal (ADR-0088). La reprise d'un retard (`M > Gt`) n'a lieu qu'à l'ouverture en écriture : une ouverture en lecture seule n'écrit rien dans l'époque, n'élargit jamais le critère quand la colonne M manque, et refuse la branche lexicale en `overloaded` quand le critère n'est pas tenu — chaîne d'analyse différente comprise, avec « the lexical index was built with another analysis chain; open the index for writing to rebuild it » (ADR-0087, ADR-0088, ADR-0106).
- **États sans commit tantivy** (ADR-0089). Deux états de `LexicalStatus` n'ont aucun `Gt` à citer et reçoivent donc un message propre, toujours en `overloaded` (503) : `Behind` sans commit, c'est-à-dire des passages sans aucun index lexical commité dans l'époque, refuse par « no lexical index is committed in this epoch although passages exist (generation G); open the index for writing to rebuild it » — l'ouverture en écriture reconstruit, elle ne rattrape pas ; `NotCertified` sans commit, c'est-à-dire une colonne `M` absente dans une époque sans index, refuse par « lexical index state is not certified for generation G; open the index for writing to repair it ». Aucun `iid` ne figure dans ces messages (INV-01). `Missing` (`M = 0`, aucune génération de l'époque n'a créé ni fait mourir un passage) n'est pas un refus : le pool est vide, et `lexical` comme `hybrid` rendent une réponse vide.
- **Branche désactivée** (`lexical.enabled: false`, ADR-0089). Une recherche `lexical` ou `hybrid` est refusée en `invalid_request` (400), message « lexical branch is disabled for this index » : la propriété est permanente et connue à la validation, et non une indisponibilité temporaire qu'on réessaie. Le mode `dense` reste servi. Le défaut de `mode` ne change pas : `hybrid` si le lexical est activé, sinon `dense`. Dans une recherche multi-index, une cible sans lexical fait refuser la requête entière, le message nommant l'index fautif, sans servir cette cible en dense. Sur les deux routes, le corps du refus porte `details = {"path": "$.mode", "reason": "lexical_branch_disabled"}` : `reason` est le discriminant stable, valeur d'un vocabulaire fermé et documenté dans `docs/05`, `path` localise le champ fautif ; `path` seul ne discriminerait pas ce refus d'un mode inconnu, dont le message cite aussi `$.mode` (ADR-0145).

## Fusion (mode `hybrid`)

- **Les deux branches utilisent le même pool** (INV-05). Chacune sort ses `candidates_per_branch` meilleurs résultats, calculés par la même règle partagée (ADR-0075).
- **`rrf`** : score = Σ 1 / (60 + rang), avec un rang qui commence à 1.
- **`relative_score`** :
  - chaque branche est normalisée min-max sur ses propres candidats, et **une branche constante** — tous ses candidats au même score, y compris une branche à un seul candidat — donne la valeur normalisée **1** à chacun d'eux ; une branche sans candidat ne contribue rien (ADR-0090). Une branche constante à 0 rendrait indiscernable « présent » de « absent » ;
  - score fusionné = α·dense + (1−α)·lexical, avec `alpha ∈ [0, 1]`, bornes comprises, et une valeur finie ; toute autre valeur est refusée en `invalid_request` (400), à la création de l'index, au `PATCH` et par requête (ADR-0090). α = 0 sert le lexical seul, α = 1 le dense seul ;
  - un document absent d'une branche y vaut 0.
- **Défaut par index** : `rrf`, qui n'a rien à régler ; ce défaut est confirmé par MES-10 (ADR-0093). On peut le changer par requête, et choisir le réglage par défaut.
- **Pour le debug**, on conserve le rang et le score de chaque résultat dans chaque branche. Le rang d'une branche est celui de sa liste de sortie (`candidates_per_branch` entrées), **après le filtre et avant `dedup` et `group_by`**, à partir de 1, l'égalité de score étant départagée par la clé (ADR-0079, ADR-0119 décision 1).
- **`score_type`** vaut `cosine`, `bm25`, `rrf` ou `relative`. Un score ne se compare pas d'une requête à l'autre.

## Regroupement

- **Ordre** (ADR-0075) : `dedup: "content"` d'abord, puis `group_by: "document"`, après la fusion et avant la lecture des payloads, sur la liste des candidats sur-échantillonnés. La fusion retire les copies une fois, et le regroupement se recomplète depuis les candidats restants ; l'ordre inverse supprimerait le représentant d'un document. Quand les candidats sont épuisés avant `k` documents, la réponse en contient moins, sans erreur.
- **`group_by: "document"`** : on garde le meilleur passage de chaque document, et `passages_per_document` (1 par défaut, 5 au maximum) ajoute d'autres passages du même document qui ont aussi matché. `k` compte alors des documents : la réponse reste une liste plate, avec au plus `k` documents distincts et au plus `k × passages_per_document` entrées, les entrées d'un document étant consécutives et les documents rangés par leur meilleur passage (ADR-0075).
- **`dedup: "content"`** : les passages qui ont le même `passage_hash` sont fusionnés, et on garde le meilleur selon l'ordre de tri en place (score décroissant, puis clé croissante).
- **Sur-échantillonnage** : la règle est calculée dans la couche de recherche partagée, là où se construit la planification ; la CLI et le serveur ne passent que `k` et les options de la requête.
  - quand on regroupe, `candidates_per_branch = clamp(k × 20, 200, 1000)` (la règle actuelle du projet pilote) ;
  - sinon, `max(k, 100)`.

## Recherche multi-index

- **Requête** : une liste `targets: [{index, filter}]`, avec un filtre par index, puisque chaque index a son propre schéma. Tous les autres champs du corps sont ceux de la recherche simple, au premier niveau et avec les mêmes bornes ; seul `filter` est propre à une cible (ADR-0110).
- **Modèle commun** : tous les index d'une recherche dense ou hybride doivent partager la même empreinte de modèle, modèles `external` compris. Sinon, erreur `incompatible_model`. En `lexical`, le modèle n'est pas comparé : aucune cible n'encode ni ne compare de vecteur (ADR-0110).
- **Encodage unique** : la requête n'est encodée qu'une fois, par le même chemin et le même cache d'instance que la recherche simple (ADR-0051), et le vecteur sert toutes les cibles (ADR-0110).
- **Par index** : pool, branches, fusion et regroupement s'exécutent séparément, puis on garde le top-k de l'index. Les cibles s'exécutent **l'une après l'autre**, dans l'ordre de `targets`, sous un seul jeton de concurrence et une seule échéance `timeout_ms` (ADR-0110). Il n'y a jamais de `dedup` ni de regroupement entre index : un même `passage_hash` présent dans deux index reste deux entrées.
- **`return.fields`** : sur des schémas hétérogènes, un nom est accepté s'il est déclaré par au moins une cible ; un nom déclaré par aucune, ou déclaré `returned: false` dans une cible, est refusé en `invalid_request` (400). Chaque résultat porte ceux des champs demandés que son index déclare et qui sont disponibles pour lui (ADR-0043, ADR-0110).
- **Branche lexicale désactivée** : si une cible d'une recherche `lexical` ou `hybrid` a `lexical.enabled` à `false`, la requête entière est refusée en `invalid_request` (400), le message nommant l'index fautif ; aucune cible n'est servie en dense à sa place (ADR-0089).
- **Fusion entre index** :
  - **unité** : le passage, ou le document sous `group_by: "document"`, ses entrées restant consécutives dans leur ordre de l'index ;
  - **mode `dense`** : par cosinus. C'est exact, car les scores sont comparables (déjà validé dans le projet pilote, `serveur_mcp/perimetres.py`) ; les unités sont triées par score décroissant, puis par nom d'`index` croissant, puis par clé croissante, et le résultat égale le tri global des top-k de chaque index (`score_type` `cosine`) ;
  - **modes `lexical` et `hybrid`** : RRF sur les rangs de chaque index, score = 1 / (60 + rang), le rang étant celui de l'unité dans la liste finale de son index, à partir de 1 ; tri par score décroissant, puis `index` croissant, puis clé croissante ; toutes les entrées d'un document regroupé portent le score de son document, et `score_type` vaut `rrf`, même avec une seule cible (ADR-0110) ;
  - **troncature** : `k` unités, soit `k` résultats, ou `k` documents distincts (paires `index`, `doc_id`) et au plus `k × passages_per_document` entrées.
- **Résultat** : chaque résultat porte son `index`, et le debug donne son `target_rank`, le rang de l'unité dans la liste finale de son index, à partir de 1 — en `lexical` et en `hybride`, c'est le rang du `1 / (60 + rang)` de la fusion entre index (ADR-0110, ADR-0119 décision 9). La réponse porte, par cible, sa `generation` et son `pool_size`, dans l'ordre de la requête (ADR-0110).

## Reclassement (`rerank`, 1.2.0, image CUDA seulement)

Le reclassement est une étape facultative, après `fetch` (ADR-0164, ADR-0165, ADR-0166) :
- la requête porte `rerank: {"candidates": N}` ; la recherche demandée (dense, lexicale ou hybride, simple ou multi-index) s'exécute avec N à la place de `k` ;
- le reranker LightOn-rerank-PW, chargé et préchauffé au démarrage depuis la section `[reranker]`, juge le texte stocké de chaque résultat contre `query`, sur le GPU, dans la tâche bloquante de la recherche et sous son échéance ;
- la réponse garde les `k` premières unités dans l'ordre de ce jugement (un passage, ou un document et ses passages sous `group_by`), avec `rerank_score` à côté du `score` de la recherche ;
- il n'y a pas de repli : un reclassement qui échoue rend l'erreur, un reclassement trop long rend `504 timeout` ;
- l'image processeur n'a pas de reranker et refuse `rerank` avec `reason: reranker_unavailable`.

La durée du reclassement entre dans `total` et apparaît dans `debug.timings_ms.rerank` ; les colonnes des analytics ne changent pas (ADR-0165, décision 8).

### Coupe, fenêtres et bornes (1.2.1)

Le reranker lit au plus 128 jetons de la requête et 512 du passage. La réponse le signale par `rerank_query_truncated` et par `rerank_truncated` sur chaque résultat ; `rerank.windows: true` juge un passage long sur au plus quatre fenêtres de 512 jetons et garde la meilleure (ADR-0168). `[reranker].max_candidates` et `[reranker].max_waiting` bornent la part du reranker sur un GPU partagé (ADR-0170).

### Quand reclasser (1.2.1, ticket 09 du projet client)

Le reranker est un modèle croisé entraîné sur des **questions en langage naturel**. Il ne gagne pas partout, et la mesure du projet client du 2026-12-18 (10 textes de référence en français technique, 40 candidats reclassés, hybride en face) le montre :

| Forme de la requête | Hybride seul | Hybride + reranker |
|---|---|---|
| question complète, passée telle quelle (213 cas, bonne clause gardée) | 93,0 % | 91,5 % |
| mots-clés écrits par un LLM, rejoués (115 cas) | 104 | 97 |
| phrase longue tirée d'un vrai cahier des charges (10 cas) | 1 | **6** |
| bout en bout, le LLM écrivant ses requêtes (122 cas) | — | −9,8 points (p = 0,043) |

Sur des requêtes en mots-clés, le meilleur `rerank_score` a une médiane de 0,72 en sigmoïde, et un quart des requêtes est sous 0,49 : le score ne se prête pas à un seuil absolu.

Règles d'usage qui en découlent :

- **reclasser** une requête formulée comme une phrase ou une question, en particulier longue et précise (exigence, clause, passage cité) : c'est là que le modèle croisé départage ce que la fusion classe mal ;
- **ne pas reclasser** une requête en mots-clés : l'hybride la sert mieux, et le reranker la dégrade ;
- **ne pas filtrer sur `rerank_score`** par un seuil absolu : comparer plutôt les deux ordres (`score` et `rank_before_rerank` sous `debug`), ou garder un seuil relatif au meilleur résultat ;
- **garder la requête sous 128 jetons** du tokenizer du reranker, ou lire `rerank_query_truncated` : une requête précédée de contexte perd sa fin (ticket 05 : 800 caractères de contexte font tomber la pertinence de 0,94 à 0,006).

**Piste non mesurée : un gabarit de requête.** Un client qui écrit ses requêtes en mots-clés pour l'hybride peut envoyer au reranker une **phrase** : la question de l'utilisateur, ou une reformulation en une phrase, plutôt que la liste de mots-clés. Crible juge `query` telle qu'elle arrive ; la piste se mesure donc côté client, en rejouant le banc du projet client avec deux `query` par question (mots-clés pour la recherche sans `rerank`, phrase pour la recherche avec `rerank`). Une instruction ajoutée par Crible devant la requête n'est pas retenue sans mesure : le modèle n'a pas été entraîné avec, et elle consommerait le budget de 128 jetons.

## Budget de latence indicatif

À remplacer par les mesures. Échelle du projet pilote. La latence **contraignante** (p95 ≤ 698 ms, MES-00) ne vaut que sur le Mac mini en conteneur, portée par `MESURER-SUR-MAC-MINI` (P10) ; les mesures prises sur la machine de développement sont **indicatives** (ADR-0129).

| Étape | Estimation | Mesure |
|---|---|---|
| Encodage de la requête (CPU, fp32) | 20 à 50 ms (estimé pour l'INT8 ; fp32 : p50 21 ms, p95 ≈ 56 ms hors conteneur, dépassement du p95 assumé, ADR-0052) | MES-05 |
| Filtre (bitmaps) | < 1 ms | MES-14 |
| Filtre d'intervalle (colonne de valeurs) | 101 à 194 ms à domaine plein, 9,1 à 49,2 ms sous un domaine réduit, à 8,58 M passages (fixtures de MES-14) ; sur l'index réel au 2026-11-06, 63,3 à 68,2 ms (`decisions`) et 41,5 à 42,5 ms (`articles`) à domaine plein, 3,8 à 4,4 ms sous domaine réduit, mesures et non cibles (rejeu de MES-14, `docs/mesures/comparaison-pgvector-2026-11-06.md`) ; 1 ms ≈ 40 000 à 110 000 iid lus (ADR-0046) | MES-14 |
| Scan binaire, index entier (7,74 M vivants) | 20 à 80 ms ; mesuré au défaut N = 5000 avec le binaire actuel : 36,6 à 37,3 ms p50 et 40,1 à 41,6 ms p95 | MES-02 (A/B du 2026-10-27, ADR-0082) |
| Scan binaire, pool de 1 M contigu | quelques ms ; mesuré : 7,10 à 7,27 ms p50 et 8,34 à 8,67 ms p95 | MES-02 (A/B du 2026-10-27, ADR-0082) |
| Scan binaire, pool de 1 M dispersé (ce qu'un filtre produit, sauf sur le champ `cluster_by`) | quelques ms ; mesuré : 11,8 ms p50 et 14,1 ms p95 à N = 1000, 14,2 ms p50 à N = 5000 | MES-02 (campagne du 2026-10-27) |
| Rescoring, N = 1000 | À chaud : 0,73 à 0,79 ms p50 et 12,0 à 17,3 ms p95. À froid partiel (pages déplacées après l'ouverture, résidence moyenne 0,51 à 0,59) : 20,3 à 24,5 ms p50. Pour mémoire, 85,0 ms p50 pour le produit scalaire seul, **seule référence à froid complet**, mesurée par un harnais `F_NOCACHE`, jamais par le moteur (ADR-0084) | MES-03 |
| Rescoring, N = 5000 (défaut, ADR-0078) | À chaud : 2,07 à 2,17 ms p50 et 17,6 à 28,7 ms p95. À froid partiel (résidence moyenne 0,78 à 0,80) : 29,2 à 33,0 ms p50. Pour mémoire, 177,5 ms p50 pour le produit scalaire seul, **seule référence à froid complet**, mesurée par un harnais `F_NOCACHE`, jamais par le moteur (ADR-0084) | MES-03 |
| Branche lexicale | à mesurer | MES-06 |
| Payload (k = 10) | ~1 ms | — |

Ces chiffres du scan sont **natifs**, mesurés sur une machine de développement chargée, et le pool dispersé coûte environ deux fois le pool contigu. La lecture de « quelques ms » et son percentile sont jugés en P8, en conteneur (ADR-0081, ADR-0082 décision 5) ; un filtre sur le champ `cluster_by` rend son pool contigu (voir « Rangement physique »).

ADR-0046 sépare les deux lignes : la valeur d'intervalle est **mesurée, pas une cible**, et le dépassement est assumé dans les budgets de bout en bout.

Les deux lignes de rescoring remplacent le budget indicatif « < 1 ms à chaud, ~10 ms à froid » par les mesures de MES-03 sur la variante livrée, `grouped` (ADR-0080), à N = 1000 et au défaut N = 5000 (ADR-0078). Le dépassement est **assumé au profit de la fidélité** : à N = 5000 à chaud, 2,1 ms de p50 dépasse encore « < 1 ms ». La cible réelle est la latence de `08-invariants-et-tests.md`, p95 au plus égal à pgvector, mesurée en P8 à titre indicatif sur la machine de développement, puis portée par `MESURER-SUR-MAC-MINI` en P10 sur le Mac mini (ADR-0129). Les chiffres à froid partiel ne jugent aucun budget : ils portent leur résidence de pages, et le froid vrai est renvoyé à P8 (ADR-0084). Le coût des clés au rescoring, distinct des produits scalaires, relève d'un ADR séparé.

Le protocole des deux lignes de la recherche dense (scan binaire et rescoring) est fixé par ADR-0077, accepté par anticipation le 2026-10-27 : N ∈ {1000, 2000, 5000}, pools construits à 1 k, 10 k, 100 k, 1 M et 7,74 M passages vivants, contigus et dispersés, et froid mesuré par copies non cachées pour le rescoring seul. Les trois lignes du scan binaire ne sont pas touchées par ADR-0078 : leur protocole est celui d'ADR-0077 et leurs chiffres ceux de MES-02, vérifiés en conteneur en P8.

Repères de lecture : la séparation de la ligne du scan le 2026-10-28 place le scan en `:144-146` et le rescoring en `:147-148`. ADR-0078 (`:144`) et ADR-0084 (`:145-146`) citent la numérotation antérieure.
