# ADR-0173 — La 1.2.1 porte des ajouts de contrat, par exception à ADR-0143

- **Statut** : Accepté (par anticipation le 2026-12-18, puis confirmé par le propriétaire après la revue de la 1.2.1, le 2026-12-18 : « les ADR sont acceptés »)
- **Date** : 2026-12-18 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), tâche `VERSION-1.2.1`
- **Remplace** : — (exception ponctuelle à ADR-0143, décision 2, sans la modifier)

## Contexte

ADR-0143 fixe une version sémantique stricte pour la ligne 1.x : un correctif (`1.x.y`, `y > 0`) ne change aucun
contrat, ni route, ni champ, ni clé, ni code d'erreur, ni valeur par défaut.

Le propriétaire a demandé le 2026-12-18 une version **1.2.1** qui corrige les neuf constats de l'intégration de la 1.2.0
par le projet client, en nommant lui-même les changements de contrat attendus : une nouvelle route de liste, un réglage de la
compaction, des champs de troncature, le statut d'un conflit de lot, des options de mémoire et de GPU. Le projet client attend
l'image `ghcr.io/mattboll514/crible:1.2.1-cuda` et son banc vérifie `--version-attendue 1.2.1`.

Au sens d'ADR-0143, ces changements font une mineure, 1.3.0.

## Décision

1. **La version s'appelle 1.2.1**, comme le propriétaire l'a demandé. L'écart à ADR-0143 est assumé pour cette version
   seulement, et la note `docs/versions/1.2.1.md` le dit en tête.
2. **Tout ajout de la 1.2.1 garde le comportement de la 1.2.0 quand on ne s'en sert pas**, sauf trois changements de
   comportement que la note liste comme tels, avec leur migration :
   - une clé `read` reçoit `404` au lieu de `403` sur une méthode qu'un chemin ne sert pas (ADR-0172) ;
   - un `batch_id` déjà appliqué par l'instance avec un autre contenu reçoit `409` à la soumission au lieu d'un job
     `failed` (ADR-0171) ;
   - le serveur met lui-même une compaction en file au seuil de morts (ADR-0167), et la mémoire GPU est rendue au-delà
     de 4 Gio (ADR-0169).
3. **Aucun format persistant ne change.** Un retour à la 1.2.0 garde les données, comme entre deux correctifs.
4. ADR-0143 reste la règle des versions suivantes.

## Conséquences

- Un client qui lit la version pour décider d'un comportement doit traiter la 1.2.1 comme une mineure.
- La note de version porte une section « Migrations côté client » pour les trois changements de comportement.
