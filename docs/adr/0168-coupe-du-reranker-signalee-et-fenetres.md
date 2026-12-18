# ADR-0168 — Coupe du reranker signalée, et fenêtres sur option

- **Statut** : Accepté (par anticipation le 2026-12-18, puis confirmé par le propriétaire après la revue de la 1.2.1, le 2026-12-18 : « les ADR sont acceptés »)
- **Date** : 2026-12-18 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), tâche `SIGNALER-COUPE-RERANK` de la version 1.2.1 (ticket 05 du projet client)
- **Remplace** : — (complète ADR-0164, décision 5, et ADR-0165, décision 4, sans modifier leur corps)

## Contexte

ADR-0164, décision 5, coupe la requête à 128 jetons et le passage à 512 avant le reclassement, en gardant leur
début. ADR-0165 ne prévoit aucun signal de cette coupe : `truncated_query` ne concerne que l'encodeur, dont la limite
est bien plus haute.

Le banc du projet client (ticket 05, 1.2.0, 20 passages réels de la base du projet client) mesure l'effet :

- un passage dont la partie utile vient après un long remplissage tombe à une pertinence médiane de 0,001, contre 0,941
  pour le même passage seul et 0,892 pour le témoin (passage puis remplissage) ;
- une requête précédée de 800 caractères tombe de 0,941 à 0,006, et `truncated_query` reste faux ;
- rien dans la réponse (`per_result`, `plan`, `timings_ms`) ne signale la coupe.

Les passages du projet client vont jusqu'à 580 jetons pour les textes de référence et 1 500 pour les feuilles de classeur.

## Décision

1. **Signal par résultat.** Toute réponse reclassée porte, sur chaque résultat qui porte `rerank_score`, le booléen
   **`rerank_truncated`** : vrai quand le reranker n'a pas lu la fin du passage, c'est-à-dire quand le passage dépasse
   512 jetons du tokenizer du reranker et qu'aucune fenêtre (décision 3) ne l'a lu jusqu'au bout.
2. **Signal pour la requête.** Toute réponse reclassée porte au premier niveau le booléen
   **`rerank_query_truncated`**, à côté de `truncated_query` : vrai quand la requête dépasse 128 jetons du tokenizer du
   reranker, et a donc été jugée sur son début. Sur `POST /v1/search`, il est au premier niveau de la réponse, une seule
   fois. Les deux membres sont absents d'une réponse sans `rerank`.
3. **Fenêtres, sur option.** `rerank` accepte le membre optionnel **`windows`** (booléen, faux par défaut). Vrai, un
   passage de plus de 512 jetons est jugé sur des fenêtres de 512 jetons, décalées de 384 (128 jetons de
   recouvrement), au plus **4 fenêtres** par passage (1 664 jetons). Le score du passage est le meilleur score de ses
   fenêtres. Au-delà de 4 fenêtres, la fin n'est pas lue, et `rerank_truncated` reste vrai. Faux, le comportement de la
   1.2.0 est inchangé, et les rangs aussi.
   - Les fenêtres ont les formes déjà préchauffées (ADR-0166) : aucune forme nouvelle.
   - Le coût du reclassement croît avec le nombre de fenêtres : un passage de 1 000 jetons en coûte 2.
4. **La requête n'a pas de fenêtres.** Une requête longue est jugée sur ses 128 premiers jetons ; le signal de la
   décision 2 permet au client de la raccourcir. La limite de 128 jetons n'est pas relevée : elle fixe les formes et la
   mémoire du reranker (ADR-0166).

## Conséquences

- **Positives** : la coupe n'est plus silencieuse. Un client peut écarter ou réécrire une requête trop longue, et
  demander les fenêtres pour des passages longs.
- **Négatives / coûts** : deux membres de plus dans la réponse reclassée, et un membre optionnel de plus dans
  `rerank`. Les fenêtres multiplient le coût du reclassement des passages longs.
- **À surveiller** : le rang des fenêtres sur un jeu de référence. Le meilleur score de plusieurs fenêtres favorise un
  passage long face à un passage court de même pertinence.

## Alternatives écartées

| Alternative | Pourquoi écartée |
|---|---|
| Signal dans `debug.per_result` seulement | Le client ne demande pas `debug` en production ; la coupe change le classement, elle doit se voir sans `debug` |
| Fenêtres par défaut | Change les rangs de tous les clients sans mesure de leur effet ; Le projet client et le banc demandent des rangs identiques sauf effet voulu |
| Garder la fin de la requête plutôt que son début | Ni l'un ni l'autre n'est juste en général ; le client sait où est la question |
| Relever les limites de 128 et 512 jetons | Change les formes préchauffées et la mémoire du GPU (ADR-0166, ticket 08) |

## Références

- ADR-0164, décision 5 ; ADR-0165 ; ADR-0166.
- Ticket 05 du projet client (`tickets-crible/05-rerank-troncature-silencieuse.md`).
