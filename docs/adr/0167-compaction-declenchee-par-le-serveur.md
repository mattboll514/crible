# ADR-0167 — Compaction déclenchée par le serveur au seuil de morts

- **Statut** : Accepté (par anticipation le 2026-12-18, puis confirmé par le propriétaire après la revue de la 1.2.1, le 2026-12-18 : « les ADR sont acceptés »)
- **Date** : 2026-12-18 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), tâche `COMPACTER-AU-SEUIL` de la version 1.2.1 (ticket 01 du projet client)
- **Remplace** : — (met en œuvre la ligne « Compaction » de `docs/02-architecture.md`, sans la changer)

## Contexte

`docs/02-architecture.md` annonce depuis la conception : « Compaction : déclenchée quand le ratio de morts atteint
`compaction.dead_ratio` (0,10 par défaut), ou à la main ». Le prédicat `needs_compaction` existe dans
`crible-store::compact`, mais aucun code du serveur ne l'appelait : jusqu'à la 1.2.0, seule la route
`POST /v1/indexes/{index}/compact` (et `crible compact`) compactait.

Le projet client a mesuré l'écart sur la 1.2.0 (ticket 01, banc `crible-repro`) : sur un index de 1 117 passages, trois renvois
du même texte de 213 passages portent les morts à 639 (ratio 0,364) et les segments de 7 à 10, sans aucune compaction,
même 60 s plus tard. Un client qui écrit par petits lots en ligne accumule des segments et des morts jusqu'à un appel
explicite, avec la clé admin.

## Décision

1. **Le serveur met lui-même une compaction en file.** Après chaque job **réussi** d'un index, l'écrivain de l'index
   relit les comptes qu'il vient de publier. Si le ratio de morts atteint `compaction.dead_ratio`, il met en file un job
   `compact`.
   - Le prédicat est celui de `needs_compaction` : au moins un passage mort, et `morts / (vivants + morts)` supérieur
     ou égal au seuil. Il est partagé par `crible-store::compact::dead_ratio_reached`.
   - Ni une compaction, ni la suppression d'un index n'en déclenchent une autre.
   - Si une compaction de cet index attend déjà dans la file, il n'en met pas une seconde.
2. **C'est un job `compact` ordinaire.** Il a son identifiant et il est visible dans `GET /v1/jobs`. Il passe après les
   jobs déjà en file, et ceux qui arrivent ensuite attendent la fin de la compaction, comme pour une compaction
   demandée à la main. Un échec suit ADR-0108 : l'écrivain rouvre l'index depuis le disque, et le prochain job réussi
   retente. Une ligne `info` « a compaction is queued: the dead ratio reached compaction.dead_ratio » nomme l'index, le
   job, le nombre de morts, le ratio et le seuil.
3. **Désactivation par index : un seuil au-dessus de 1.** Le ratio de morts ne dépasse jamais 1 : un
   `compaction.dead_ratio` de 2, posé par `PATCH /v1/indexes/{index}`, désactive le déclenchement automatique de cet
   index. Aucun réglage nouveau n'est ajouté.
4. **La CLI ne change pas.** `crible compact` reste un geste explicite, et les commandes d'écriture de la CLI ne
   compactent pas d'elles-mêmes.

## Conséquences

- **Positives** : la conception est tenue. Un client qui écrit par petits lots n'a plus besoin de la clé admin pour
  garder un index compact, et le projet client peut retirer son contournement (compaction lancée par son API).
- **Négatives / coûts** :
  - une compaction suspend l'écrivain de l'index pendant sa copie : les écritures suivantes attendent derrière elle.
    Sur un grand index (projet pilote, 9,6 M passages), une écriture qui fait passer le seuil déclenche une longue
    compaction, alors qu'elle ne se faisait jusqu'ici qu'à la main ;
  - un index qui passait au-dessus du seuil sans être compacté le sera au premier job réussi après la montée de
    version.
- **À surveiller** : la durée des compactions déclenchées sur un grand index, et une compaction qui échoue en boucle
  (une ligne `error` à chaque job réussi). Un index qui ne doit pas être compacté automatiquement reçoit un seuil
  au-dessus de 1.

## Alternatives écartées

| Alternative | Pourquoi écartée |
|---|---|
| Corriger la documentation et laisser la compaction au client | Contredit `docs/02` et oblige le client à détenir la clé admin |
| Une tâche périodique qui examine les index | Un minuteur de plus, et un délai sans raison : le ratio ne change qu'à la fin d'un job |
| Compacter dans le job d'écriture lui-même | Le job du client durerait le temps de la compaction, et un échec de compaction ferait échouer une écriture réussie |
| Un réglage `compaction.auto = false` | Un seuil au-dessus de 1 suffit, sans clé nouvelle dans `index.json` |
| Déclencher aussi sur le nombre de segments | Hors du seuil décidé par la conception ; à mesurer d'abord |

## Références

- `docs/02-architecture.md`, section « Mises à jour », ligne « Compaction » ; ADR-0017, ADR-0107, ADR-0108.
- Ticket 01 du projet client (`tickets-crible/01-compaction-jamais-declenchee.md`).
- Tests : `crates/crible-server/tests/compaction_automatic.rs`.
