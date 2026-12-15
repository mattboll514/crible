# ADR-0165 — Membre `rerank` de la recherche

- **Statut** : Accepté (accepté par anticipation par le propriétaire le 2026-12-14, sa réponse : « pour tout les ADR a ecrire considere qu'ils sont accepté par anticiaption » ; forme de l'API validée le même jour : « ok parfait »)
- **Date** : 2026-12-14 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), version 1.2.0
- **Remplace** : — (complète ADR-0110, ADR-0119 et ADR-0145)

## Contexte

Le reranker d'ADR-0164 s'applique **après** la recherche, dense, lexicale ou hybride, sur ses N
premiers résultats, en option dans chaque requête. Il n'existe que dans l'image CUDA (ADR-0162) ;
dans l'image processeur, le demander doit rendre une erreur claire.

Les corps de recherche sont fermés (`deny_unknown_fields`) : en 1.1.0, un membre `rerank` rend déjà
`400 invalid_request`, mais avec un message de sérialisation qui ne dit pas pourquoi. La ligne 1.x
n'accepte que des ajouts dont l'absence garde le comportement précédent (ADR-0143), et le
vocabulaire de `details.reason` est fermé (ADR-0145).

## Décision

1. **Un membre facultatif `rerank`**, sur `POST /v1/indexes/{index}/search` et sur
   `POST /v1/search` : un objet fermé à une clé, `{"candidates": N}`, avec N entier de **1 à 200**.
   Son absence garde exactement le comportement de 1.1.
2. **Sémantique : un post-traitement de la réponse.** Le serveur exécute la recherche demandée
   avec N à la place de `k`, puis reclasse ces N résultats et rend les `k` premiers.
   - Sans `group_by`, un résultat est un passage, et son rang suit son score de reranker.
   - Avec `group_by`, un résultat est un document avec ses passages rendus : chaque passage rendu
     reçoit un score, le document prend le meilleur score de ses passages, et ses passages restent
     groupés, dans l'ordre de leur score.
   - En multi-index, le reclassement porte sur les N premiers résultats de la fusion entre index,
     chaque cible étant interrogée avec N comme `k`.
   - Les égalités de score gardent l'ordre de la recherche.
   - **N ≥ k** est exigé, `k` étant compté comme dans la requête (passages, ou documents sous
     `group_by`).
3. **Texte reclassé** : le texte stocké du passage, qui est l'entrée de l'encodeur (ADR-0011,
   ADR-0020), sans le préfixe de l'encodeur. Il est lu même quand la requête demande
   `return.text = false`, et retiré ensuite de la réponse.
4. **Réponse** :
   - chaque résultat d'une recherche reclassée porte un membre **`rerank_score`** (nombre), absent
     sinon ;
   - `score` et `score_type` gardent le score de la recherche, ce qui laisse voir les deux
     classements ;
   - `debug.timings_ms` porte une clé **`rerank`**, en millisecondes, `0.0` quand la requête ne
     reclasse pas ; `debug.per_result` porte **`rank_before_rerank`** (rang de 1 à N) pour une
     recherche reclassée, absent sinon ;
   - `took_ms` et `timings_ms.total` comprennent le reclassement.
5. **Erreurs**, avec les codes existants et trois valeurs nouvelles de `details.reason`, qui
   entrent dans le vocabulaire fermé d'ADR-0145 :
   - pas de reranker dans l'instance (image processeur, ou `[reranker]` absent de la
     configuration) : `400 invalid_request`,
     `details = {"path": "$.rerank", "reason": "reranker_unavailable"}`, avec le message
     « reranking is not available in this instance: it needs the CUDA image and a [reranker]
     section » ;
   - requête sans texte (`vector` seul) : `400 invalid_request`,
     `details = {"path": "$.query", "reason": "rerank_needs_query"}` ;
   - N < k : `400 invalid_request`,
     `details = {"path": "$.rerank.candidates", "reason": "rerank_candidates_below_k"}` ;
   - N hors de 1 à 200, ou clé inconnue dans `rerank` : le refus `400 invalid_request` des autres
     membres hors domaine ;
   - l'échéance (`timeout_ms`) couvre le reclassement : `504 timeout` plutôt qu'un résultat
     partiel.
6. **Configuration** : une section facultative `[reranker]`, avec une clé `model`, le nom d'un
   dossier de modèle de nature `reranker` sous la racine des modèles. Sa présence dans un binaire
   sans l'option `cuda`, ou avec `[encoder].device = "cpu"`, est une erreur de démarrage qui nomme
   la section.
7. **Concurrence** : le reranker a une session unique ; deux reclassements simultanés passent l'un
   après l'autre sur le GPU. Le sémaphore des recherches (`[server].max_concurrent_searches`) ne
   change pas.
8. **Analytics** : aucun changement de format d'`analytics.sqlite` ni de la liste fermée des
   événements (ADR-0117) ; la durée du reclassement entre dans `total`. Aucun journal ne porte le
   texte de la requête ni celui d'un passage (ADR-0014).
9. **Client Python** : `search` et `search_multi` reçoivent un argument nommé `rerank`, transmis tel
   quel. **CLI** : `crible eval` reçoit `--rerank <N>` et `--reranker <dossier>`, pour mesurer la
   qualité avec et sans reranker (MES-19).

## Conséquences

- **Positives** :
  - Un ajout rétrocompatible au sens d'ADR-0143 : sans `rerank`, rien ne change.
  - La même forme sur les deux routes et dans les trois modes.
  - Le classement de la recherche reste visible (`score`, `rank_before_rerank`).
- **Négatives / coûts** :
  - Une recherche reclassée lit N textes au lieu de k ; la lecture est mesurée dans
    `timings_ms.fetch`.
  - Sous `group_by`, seuls les passages rendus du document sont reclassés, pas tous ses passages.
- **À surveiller** : la latence p95 avec N = 100 (MES-19), et le taux de `504` si des clients
  demandent N = 200 avec un `timeout_ms` court.

## Alternatives écartées

| Alternative | Pourquoi écartée |
|---|---|
| Reclasser les passages avant le regroupement | Deux sémantiques selon la route ; le multi-index regroupe par cible avant la fusion |
| Remplacer `score` par le score du reranker | Perd le score de la recherche, et change le sens de `score_type` |
| `501` ou un code d'erreur nouveau | Le code `invalid_request` avec une `reason` suit ADR-0145 |
| Un réglage d'index qui active le reranker | Le reranker est une propriété de l'instance et de la requête, pas des données |
| Une nouvelle colonne d'analytics | Changerait un format persistant dans une mineure (ADR-0143) |

## Complément du 2026-12-15 (évaluation locale avec reranker)

Un retrait d'une partie de la décision 9, sans changement des autres décisions.

**Statut du complément** : accepté par le propriétaire le 2026-12-15 (« ok pour le complément d'ADR »).

**Constat.** La décision 9 prévoit que `crible eval` reçoive `--rerank <N>` **et** `--reranker <dossier>`, ce dernier pour mesurer la qualité avec reranker sans instance, en mode local. Seul `--rerank <N>` est livré dans RECHERCHE-RERANK, et seulement avec `--url`.

**Décision.**

1. `crible eval --rerank <N>` ne vaut qu'en **mode API** (`--url`) : il ajoute `{"rerank": {"candidates": N}}` à chaque requête, et le rapport écrit `rerank` dans `source`.
2. En **mode local**, `--rerank` est refusé avec un message qui nomme `--url` : le reranker ne tourne que dans l'image CUDA, sur le GPU de l'instance.
3. **`--reranker <dossier>` n'est pas livré.** Un besoin futur d'évaluation locale avec reranker demandera son propre ADR.

**Raison.** Le reranker est une propriété de l'instance (décision 2 d'ADR-0164 : CUDA seulement, une session chargée au démarrage). Une évaluation locale devrait charger le reranker hors du serveur, sur le GPU de la machine qui évalue, avec ses formes et son préchauffage (ADR-0166). C'est un second chemin d'exécution à tester pour un besoin que le mode API couvre : MES-19 mesure la qualité et la latence de l'instance servie, et l'a fait entièrement par `--url`.

## Références

- ADR-0011, ADR-0014, ADR-0020, ADR-0110, ADR-0117, ADR-0119, ADR-0143, ADR-0145, ADR-0162,
  ADR-0164 ; `docs/03-recherche.md`, `docs/05-api.md` ; MES-19.
