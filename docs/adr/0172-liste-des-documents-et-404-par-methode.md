# ADR-0172 — Liste des documents livrée en 1.2.1, et rôle demandé par méthode

- **Statut** : Accepté (par anticipation le 2026-12-18, puis confirmé par le propriétaire après la revue de la 1.2.1, le 2026-12-18 : « les ADR sont acceptés »)
- **Date** : 2026-12-18 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), tâche `LISTER-DOCUMENTS` de la version 1.2.1 (ticket 04 du projet client)
- **Remplace** : — (met en œuvre ADR-0130, décision 6, avant P9 ; complète ADR-0118, décision 6, et ADR-0100)

## Contexte

ADR-0130 (décision 6) décide une route `GET /v1/indexes/{index}/documents?limit=&after=`, à livrer avec le tableau de
bord de P9. P9 est reportée après J10 (ADR-0136), et la route n'existe pas en 1.2.0. Le projet client en a besoin tout de suite
(ticket 04) : il tient dans Postgres l'état de ce qu'il a poussé dans Crible, et ne peut ni vérifier que Crible contient
ce que Postgres croit (volume perdu, instantané plus ancien restauré, réconciliation interrompue), ni retrouver les
documents orphelins à supprimer. Son contournement compare un compte de documents, puis renvoie tout à l'écart.

Le même ticket relève qu'une clé `read` reçoit `403` sur `GET /v1/indexes/{index}/documents`, alors que les clés
`write` et `admin` reçoivent `404`. La cause est dans le montage des rôles : `protect` posait le middleware de rôle par
`Router::route_layer`, qu'axum 0.8 applique avec `MethodRouter::layer`. Cette couche enveloppe aussi la réponse à une
méthode que le chemin ne sert pas. Le rôle était donc demandé avant la méthode : `GET …/compact` rendait `403` aux clés
`read` et `write`, et `404` à `admin`.

ADR-0130 fixe la forme : rôle `read`, corps `{ "documents": [ … ] }`, pagination par `doc_id` avec un curseur `after`
exclusif, `limit` borné comme les autres routes de lecture, aucun texte par défaut et aucun id interne. Il ne fixe ni
la borne, ni la génération lue, ni l'opération d'analytics.

## Décision

1. **La route est livrée en 1.2.1**, telle qu'ADR-0130 la décide. Chaque entrée porte `doc_id`, `doc_hash` et les champs
   de document déclarés `returned`, sans texte ni passage : la route d'un document les rend. `doc_hash` permet à un
   client de comparer son état à celui de Crible sans relire les passages.
2. **Ordre et curseur.** Les documents viennent par `doc_id` croissant, en octets UTF-8 : c'est la collation `BINARY` de
   la clé primaire de `documents`, et l'ordre de `str` en Rust. `after` est exclusif. Une page plus courte que `limit`
   est la dernière ; aucun curseur n'est rendu, et le corps garde sa clé unique.
3. **Borne.** `limit` va de 1 à 1 000, 100 par défaut, comme `GET /v1/debug/queries`. Une autre valeur, ou un paramètre
   autre que `limit` et `after`, rend `400 invalid_request` avant toute lecture. Un index inconnu rend
   `404 unknown_index`.
4. **Génération.** La page est lue dans la base de l'époque de l'instantané publié, à sa génération, à la règle de la
   lecture d'un document (ADR-0107, décision 6) : une ligne écrite après l'instantané est omise, un document retiré
   n'y figure plus. Deux pages lues de part et d'autre d'une publication peuvent différer. Une réconciliation se fait
   donc index au repos, ce que la documentation dit.
5. **Analytics.** La route compte sous une opération nouvelle, `list_documents`. La liste fermée d'ADR-0118
   (décision 6) passe de onze à douze opérations. Aucun texte, aucun `doc_id` et aucun curseur n'entre dans les
   analytics (INV-13).
6. **Rôle demandé par méthode.** `protect(router, auth, role)` est remplacé par `guard(method_router, auth, role)`, posé
   sur chaque `MethodRouter` par `MethodRouter::route_layer`, qui n'enveloppe que les handlers. Une méthode que le
   chemin ne sert pas rend le même `404 not_found` à toutes les clés. Une méthode servie garde son rôle : une clé
   `read` reçoit toujours `403` sur `POST …/compact`. Deux familles peuvent partager un chemin avec des rôles
   différents : `GET …/documents` demande `read`, et `POST` ou `PATCH` sur le même chemin demande `write`.
7. **Client Python.** `Crible.list_documents(index, *, limit=None, after=None)` et son pendant asynchrone envoient
   seulement les paramètres donnés.

## Conséquences

- `docs/05-api.md` : ligne du tableau des routes, paragraphe de la liste paginée, seize routes du registre au
  démarrage, et une phrase sur le `404` par méthode. `docs/06-observabilite.md` : opération `list_documents`.
- Le test des routes (`openapi_routes.rs`) compte 22 opérations. Aucune exception n'est ajoutée.
- Tests : `crible-store/tests/read_pool.rs` (ordre, curseur, génération), `crible-server/tests/routes_documents_list.rs`
  (page, retrait, paramètres, rôles, `404` par méthode), le test des opérations fermées, et le client Python (unitaire
  et contre un serveur).
- Changement de contrat pour un client : une clé `read` qui recevait `403` sur une méthode absente reçoit `404`. Aucun
  client ne devrait s'appuyer sur ce `403`.
- `/ui` (ADR-0130, décisions 2 et 4) reste à livrer avec P9.
