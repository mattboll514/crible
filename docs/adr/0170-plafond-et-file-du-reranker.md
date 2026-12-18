# ADR-0170 — Plafond de candidats et file bornée du reranker

- **Statut** : Accepté (par anticipation le 2026-12-18, puis confirmé par le propriétaire après la revue de la 1.2.1, le 2026-12-18 : « les ADR sont acceptés »)
- **Date** : 2026-12-18 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), tâche `BORNER-RERANKER` de la version 1.2.1 (ticket 07 du projet client)
- **Remplace** : — (complète ADR-0165, décision 1, sans modifier son corps)

## Contexte

Le reranker n'a qu'une session, et deux reclassements passent l'un après l'autre (ADR-0165). La 1.2.0 n'a aucune
borne propre au reranker : `rerank.candidates` va de 1 à 200, borne fixe, et un reclassement attend la session aussi
longtemps qu'il le faut, sous la seule limite des recherches concurrentes (`[server].max_concurrent_searches`).

Sur le DGX Spark, le GPU est partagé avec le LLM du projet client (ticket 07) :

- des reclassements de 50 candidats enchaînés sans pause font tomber le LLM de 33,4 à 16,7–25,2 jetons/s ;
- trois fils de reclassements de 50 candidats s'empilent derrière la session unique : p50 de 4 013 ms, sans 503 ni
  borne (banc `crible-repro`, 1.2.0).

## Décision

1. **Plafond de candidats.** `[reranker].max_candidates` (entier de 1 à 200, 200 par défaut) borne
   `rerank.candidates`. Une requête au-delà est refusée en `400 invalid_request`, chemin `$.rerank.candidates`, avec le
   message « '$.rerank.candidates' must be between 1 and <plafond> », comme la borne fixe de la 1.2.0. Le refus suit
   celui d'une instance sans reranker et précède ceux d'ADR-0165 (décision 5 : `query`, puis `N >= k`) : il arrive
   donc avant la prise du jeton de recherche. La clé est écrite à sa valeur par défaut quand la section l'omet, pour que
   `CRIBLE_RERANKER__MAX_CANDIDATES` vise une clé existante (ADR-0097).
2. **File bornée.** `[reranker].max_waiting` (entier, 0 ou plus ; absent par défaut, c'est-à-dire sans borne) borne
   le nombre de reclassements qui **attendent** la session pendant qu'un autre la tient. Un reclassement de plus rend
   `503 overloaded`, avec `Retry-After: 1` comme tout `overloaded` (ADR-0103), et le message « the reranker is busy:
   <n> reranks are already running or waiting », où `<n>` compte celui qui tient la session et ceux qui attendent. Il
   est refusé au moment où il demanderait la session, après la recherche : son jeton de recherche est rendu.
   `max_waiting = 0` ne laisse passer qu'un reclassement à la fois. Sans valeur par défaut à écrire, la clé ne se
   surcharge par l'environnement que si le fichier la nomme.
3. **Les défauts gardent le comportement de la 1.2.0.** Sans réglage, le plafond est 200 et l'attente n'est pas
   bornée. Les deux réglages ne valent que dans une instance qui a un `[reranker]`.
4. **Pas de limite de débit.** Aucun plafond de candidats par seconde ni priorité : la file bornée suffit à empêcher
   l'empilement, et le débit du LLM voisin se règle par le plafond et la file. `docs/07` décrit la cohabitation avec un
   LLM sur le même GPU.

## Conséquences

- **Positives** : l'exploitant d'un GPU partagé borne la part du reranker, et un client reçoit un refus explicite
  qu'il sait rejouer, au lieu d'une latence qui triple.
- **Négatives / coûts** : deux clés de plus dans `[reranker]`. Avec `max_waiting`, un pic de reclassements rend des
  `503` que le client doit rejouer.
- **À surveiller** : la part de `503` sous la charge réelle du projet client, et le débit du LLM pendant les reclassements
  (`contention --llm-url` du banc).

## Alternatives écartées

| Alternative | Pourquoi écartée |
|---|---|
| Ramener `candidates` au plafond sans refus | Le client croirait avoir reclassé N candidats ; un refus est explicite |
| Limite de débit (candidats par seconde) | Un minuteur et un état de plus ; la file bornée et le plafond suffisent à éviter l'empilement |
| Priorité entre reclassements | Une seule session, et aucun besoin exprimé |
| Borner par défaut | Change le comportement des clients de la 1.2.0 sans mesure |

## Références

- ADR-0103, ADR-0164, ADR-0165, ADR-0166.
- Ticket 07 du projet client (`tickets-crible/07-contention-gpu-reranker.md`).
