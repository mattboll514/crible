# ADR-0171 — Conflit d'un lot en ligne rendu dès la soumission quand l'instance le connaît

- **Statut** : Accepté (par anticipation le 2026-12-18, puis confirmé par le propriétaire après la revue de la 1.2.1, le 2026-12-18 : « les ADR sont acceptés »)
- **Date** : 2026-12-18 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), tâche `CONFLIT-A-LA-SOUMISSION` de la version 1.2.1 (ticket 06 du projet client)
- **Remplace** : — (modifie ADR-0107, décision 3, pour les lots en ligne seulement)

## Contexte

ADR-0107, décision 3 : `batch_conflict` (409) est rendu par le job d'un lot en ligne ou déposé, « jamais par la
soumission ». La soumission rend `200` ou `202`, et le conflit n'apparaît qu'à l'état terminal du job. Un client qui ne
suit pas son job croit son écriture acceptée (ticket 06 du projet client ; banc `crible-repro`, 1.2.0 : `HTTP 202` à la
soumission, job `failed` en `batch_conflict`).

Le conflit se décide sur le manifeste. Pour un lot en ligne, ce manifeste porte les empreintes des fichiers du lot,
vecteurs compris : il n'existe qu'après l'encodage, dans le job. La soumission ne peut donc pas comparer les
manifestes. Elle peut comparer le **contenu de la requête**.

## Décision

1. **Empreinte du contenu.** Pour chaque lot en ligne appliqué avec succès, l'écrivain de l'index retient l'empreinte
   SHA-256 de son contenu : la forme JSON canonique de `documents` et de `deletions` de la requête, sans `batch_id` ni
   `mode`. Les corps sont typés et leurs objets libres sont des tables ordonnées : deux requêtes qui ne diffèrent que
   par l'ordre de leurs clés ont la même empreinte. SHA-256 vient de `sha2`, déjà dépendance du serveur (ADR-0100) ;
   l'empreinte ne sort pas du processus, et `blake3`, celui des manifestes, n'est pas ajouté au serveur.
2. **Refus à la soumission.** `POST /v1/indexes/{index}/documents` calcule l'empreinte de la requête. Si son `batch_id`
   a été appliqué **par cette instance depuis son démarrage** avec une autre empreinte, la soumission rend tout de suite
   `409 batch_conflict`, sans job, avec un message qui nomme le `batch_id`. Le contrôle suit la validation de la forme
   du corps et précède la mise en file. Le même contenu passe : un rejeu reste un rejeu (INV-10).
3. **Le job garde son contrôle.** Le contrôle du manifeste dans le job ne change pas : il couvre un lot appliqué avant
   le démarrage, un lot déposé, et un lot dont l'empreinte n'est plus retenue. Dans ces cas, le conflit reste rendu par
   le job, comme en 1.2.0.
4. **Mémoire bornée.** L'écrivain retient au plus 4 096 empreintes par index, les plus récentes. Rien n'est écrit sur
   le disque : le format de l'index ne change pas.

## Conséquences

- **Positives** : le cas courant — un client qui rejoue un `batch_id` avec un autre contenu peu après — reçoit un 409
  immédiat.
- **Négatives / coûts** : le refus à la soumission n'est pas garanti. Après un redémarrage, ou au-delà de 4 096 lots
  depuis le même `batch_id`, le conflit revient au job. Un client doit donc toujours lire l'état terminal de son job.
- **À surveiller** : un besoin de garantie après redémarrage, qui demanderait d'écrire l'empreinte dans la table
  `batches`, donc un changement de format.

## Alternatives écartées

| Alternative | Pourquoi écartée |
|---|---|
| Écrire l'empreinte dans la table `batches` ou dans le rapport stocké | Change le format de `records.sqlite` ; un retour à la 1.2.0 lirait un rapport inconnu |
| Comparer les manifestes à la soumission | Le manifeste d'un lot en ligne n'existe qu'après l'encodage |
| Garder le seul contrôle du job | C'est le défaut du ticket 06 |

## Références

- ADR-0055, ADR-0056, ADR-0107 ; INV-10.
- Ticket 06 du projet client (`tickets-crible/06-conflit-de-lot-detecte-tard.md`).
