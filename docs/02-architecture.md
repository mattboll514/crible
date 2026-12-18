# 02 — Architecture

## Vue d'ensemble

```
 Producteurs (Python, hors du moteur)                     Clients
 ┌───────────────────────────────┐                ┌────────────────────┐
 │ quotidien : Mac natif (MPS)   │──┐          ┌──│ MCP le projet pilote     │
 │ campagnes : OVH (CUDA)        │  │  lots    │  │ (client Python)    │
 └───────────────────────────────┘  │ Parquet  │  └────────────────────┘
                                    ▼          │ HTTP /v1
                    ┌──────────────────────────┴──────────────┐
                    │ Instance Crible (une par projet)        │
                    │  API REST /v1 : auth, limites, jobs     │
                    │  ├─ écrivain : un par index, file bornée│
                    │  ├─ recherche : instantanés, pool rayon │
                    │  ├─ encodeur de requêtes (ONNX fp32)    │
                    │  └─ analytics + journal (asynchrones)   │
                    │  index : articles, jorf, decisions, …   │
                    └─────────────────────────────────────────┘
                      volumes : data · models · exchange
```

La même instance sert le tableau de bord **statique et en lecture seule** sous `/ui`, hors de l'espace `/v1` : les actifs sont embarqués dans le binaire et les appels de la page passent par l'API, avec une clé d'API (ADR-0130).

## Instance, index, documents, passages

- **Une instance par projet** (ADR-0002). Elle a son conteneur, ses volumes, sa config et ses analytics. Une même image sert à lancer N services.
- **Plusieurs index par instance** (ADR-0003). La règle de découpage :
  - même schéma, même découpage et même gabarit ⇒ même index ;
  - ce qui ne diffère que par une valeur ⇒ un champ filtrable.
- **Un document se compose de passages.** Le document est l'unité de mise à jour ; le passage est l'unité de recherche.

Découpage validé pour le projet pilote (cas réel de la v1) :

| Index | Corpus du projet pilote actuels | Unité | Champs propres (indicatif) |
|---|---|---|---|
| `articles` | textes_vigueur + textes_hors_vigueur | article | num, texte_cid, hiérarchie, date_debut, date_fin, fonds |
| `jorf` | jorf_normatif | article publié | nature, date de publication |
| `decisions` | juri_texte_integral + juri_sommaires | passage (une partie ou le sommaire) | juridiction, formation, date, numéro ; `partie` au niveau du passage |
| `titres` | titres_textes | titre | nature, dates |
| `sarde` | sarde | bloc | thème |
| `dole` | dole | dossier | type, dates |

Le schéma exact de chaque index est l'objet de la tâche `DEFINIR-INDEX-PILOTE` (P10, ADR-0129).

## Identifiants

- **Id externe du document** (`doc_id`) : chaîne UTF-8 d'au plus 512 octets, fournie par le producteur.
- **Clé de passage** : `doc_id#ord`, où `ord` (`u32`) est la position du passage dans le document, à partir de 0.
- **Id interne (`iid`)** : `u32` dense, attribué à l'attache par ordre croissant.
  - Un segment couvre une plage contiguë d'iid.
  - Un iid n'est jamais réutilisé au sein d'une époque.
  - Les iid sont renumérotés à chaque compaction (nouvelle époque).
- **INV-01** : aucun iid ne sort du moteur, ni dans l'API, ni dans les logs, ni dans les analytics.

## Organisation sur disque

```
data/                                   # volume Docker nommé (mmap rapide)
  instance.json                         # format_version, created_at
  analytics.sqlite                      # analytics agrégées (toute l'instance)
  debug.sqlite                          # journal de debug (opt-in)
  jobs.sqlite                           # jobs d'écriture de l'instance, consultables après un redémarrage (ADR-0103)
  tmp/online-<batch_id>/                # lot interne du mode en ligne, protégé par un verrou de présence, supprimé par un garde (ADR-0055, ADR-0056)
  tmp/online-<batch_id>.lock            # verrou de présence du lot en ligne ; un lot est vivant tant qu'il est tenu (ADR-0056)
  tmp/deleted-<index>-<job_id>/         # index supprimé, renommé puis effacé par le job delete_index (ADR-0105)
  indexes/<index>/
    index.json                          # config de l'index, figée + réglable
    WRITER_LOCK                         # verrou d'écrivain de l'index : pris par le serveur tant qu'il le sert et par toute commande d'écriture de la CLI (ADR-0116)
    CURRENT_EPOCH                       # époque courante (écrit tmp puis rename)
    epochs/<epoch>/
      records.sqlite                    # ÉTAT DE RÉFÉRENCE (WAL)
      segments/<segment_id>/
        segment.json                    # iid_start, count, dims, checksums, generation, batch_id
        vectors.f16                     # n × d × 2 octets, fp16 little-endian (ou vectors.f32)
        codes.bin                       # count × ceil(dims/64) × 8 octets, codes binaires (dérivé ; ADR-0069)
      lexical/                          # index tantivy (dérivé)
      manifests/<generation>.json       # vue dérivée d'une génération
      cache/                            # bitmaps sérialisées, estampillées par génération (dérivé)
models/<model_name>/                    # volume : model.json, model.onnx, model.int8.onnx, tokenizer.json
exchange/                               # dossier monté : inbox/ (lots), outbox/ (exports), snapshots/ (instantanés, ADR-0064)
```

`jobs.sqlite` n'appartient à aucune époque : c'est la table des jobs d'écriture de l'instance, versionnée par sa propre table `meta` (`format_version = 1`), ouverte et écrite par `crible-store` avec les réglages de connexion de `records.sqlite` (ADR-0103). Elle survit à la suppression d'un index.

Tout ce qui est marqué « dérivé » se reconstruit à partir de `records.sqlite` et des fichiers `vectors.*`. La reconstruction a lieu à l'ouverture en **écriture** ; une ouverture en lecture seule n'écrit rien sous le dossier de l'index — à la seule exception des fichiers que SQLite gère lui-même en mode WAL, `-wal` et `-shm` (ADR-0038) — et tient en RAM ce qu'elle doit reconstruire (ADR-0069, ADR-0087, ADR-0116). La phrase vaut pour `lexical/` sans exception. Pour `lexical/`, « absent » et « illisible » ont la même conséquence : un état indécidable est reconstruit à l'ouverture en écriture, et la lecture seule publie l'instantané sans lecteur lexical (ADR-0088).

Deux fichiers méritent une description de format propre :

- **`CURRENT_EPOCH`** : un nombre décimal ASCII suivi d'un saut de ligne, sans version propre. La version des formats est portée par `meta.format_version` de `records.sqlite` et par les `format_version` des fichiers de l'époque. Le fichier est écrit dans `tmp-CURRENT_EPOCH`, puis fsync, renommage et fsync du dossier de l'index ; `meta.epoch` en garde une copie, vérifiée à l'ouverture : un désaccord est une erreur interne. `create` fsynce les dossiers de l'époque de bas en haut (`segments/`, puis le dossier de l'époque, puis `epochs/`) avant d'écrire `CURRENT_EPOCH`.
- **`manifests/<generation>.json`** : un JSON canonique — clés triées, compact (ADR-0027) ; versionné (INV-15) — dérivé de SQLite, jamais source de vérité (ADR-0016). Il porte `epoch`, `format_version` (1), `generation` et `segments`, la liste des segments de la génération, triée par `iid_start` puis par `segment_id`. Chaque segment y reprend les champs de son `segment.json` (`iid_start`, `count`, `dims`, `format_version`, `generation`, `batch_id`, `checksums`) et son `segment_id`, tiré du nom du dossier. Il est écrit de façon atomique — fichier `tmp-`, fsync, renommage, fsync du dossier — et la reprise le reconstruit depuis SQLite et les `segment.json` s'il manque.

Hors du volume de données, l'instantané ajoute un troisième fichier de format propre :

- **`exchange/snapshots/<index>-e<E>-g<G>/snapshot.json`** (ADR-0064) : un JSON canonique, **versionné** (`format_version` 1, INV-15) et **sans horodatage**, écrit après la copie de l'instantané — fichier temporaire, fsync, renommage, fsync du dossier. Il porte le nom de l'index, l'époque source E, la génération G et, pour chaque fichier copié sauf lui-même, son chemin relatif, sa taille et son blake3 (`blake3:<hex>`), triés par chemin. Il **atteste une copie de fichiers** : il ne décrit pas une génération, ne remplace ni `manifests/<G>.json` ni `meta.generation`, et la restauration ne s'en sert pas comme source de vérité. Sa présence à la racine du dossier est le signal que la copie est allée au bout.

## Tables SQLite (`records.sqlite`, une base par époque)

| Table | Colonnes principales |
|---|---|
| `meta` | `generation`, `epoch`, `format_version`, `next_iid`, `passage_change_generation` |
| `batches` | `batch_id` (PK), `generation`, `applied_at`, `manifest_blake3`, `manifest` (JSON), `report` (JSON) |
| `segments` | `segment_id`, `iid_start`, `count`, `generation`, `batch_id`, `checksums` |
| `documents` | `doc_id` (PK), `doc_hash`, `fields` (JSON canonique), `updated_generation` |
| `passages` | `iid` (PK), `doc_id`, `ord`, `text` (zstd), `passage_hash`, `fields` (JSON), `segment_id`, `created_generation`, `dead_since_gen` (NULL = vivant) |

Index SQLite : `passages(doc_id)`, `passages(dead_since_gen)`.

- Les segments d'une époque **compactée** portent des identifiants qui ne viennent d'aucune attache (ADR-0115). `segments.segment_id` vaut `c<époque construite>-<iid_start>`, où `iid_start` est le premier iid que le segment couvre, écrit sur **dix chiffres avec les zéros de tête** (par exemple `c3-0000000000` pour le premier segment de l'époque 3) ; ce nom est aussi celui du dossier sous `segments/`. `segments.batch_id` vaut `compaction-e<E>-e<E+1>`, où `E` est l'**époque source** et `E+1` l'**époque construite** (par exemple `compaction-e3-e4` pour une compaction qui part de l'époque 3). Ce `batch_id` ne correspond à **aucune ligne de `batches`** — une compaction n'est pas une attache — et c'est un **marqueur de provenance**, jamais une clé étrangère : le rejeu d'INV-10 ne s'y applique pas, et l'historique de `batches` reste celui de l'époque source, recopié à l'identique.

- `meta.passage_change_generation` est la **dernière génération qui a créé ou fait mourir un passage** dans l'époque (`0` si l'époque n'en a jamais porté). Elle sert à définir un index lexical à jour, avec la charge utile du dernier commit tantivy (ADR-0088). Elle est écrite dans la transaction de l'étape 3, n'est pas modifiée par une génération qui ne crée ni ne tue aucun passage, et une colonne absente se lit `NULL` : la colonne est optionnelle et additive, sans changement de `format_version` (ADR-0088).

- `batches.manifest_blake3` est le digest blake3 des octets de `manifest.json` tels que lus, sous la forme `blake3:<hex>`, `<hex>` en hexadécimal minuscule (ADR-0041). Il identifie le contenu du manifeste pour comparer deux tentatives du même `batch_id` ; ce n'est pas un contrôle d'intégrité.
- Une ligne `documents` n'existe que pour un document vivant. Sa suppression appartient à la transaction du commit de génération, que le document soit nommé dans `deletions` ou absent d'un lot `replace_all` (ADR-0041). Un document ré-ajouté ensuite est un document neuf.
- `documents.updated_generation` est la génération de la **dernière écriture de la ligne `documents`** : création par une attache, mise à jour de champs par une attache ou par un patch (ADR-0060). Elle sert à sélectionner les documents dont les champs ont changé, pour que leurs passages héritent des nouvelles valeurs lors de la construction des bitmaps. Le `doc_hash` d'un document patché ne change pas : les champs de document sont hors du hash (ADR-0055, `docs/04`).

En v1, les champs sont stockés en JSON canonique (ADR-0019). Les bitmaps et les colonnes de valeurs en sont dérivées.

## Générations et point de commit

Chaque changement visible crée une génération G+1. Le **point de commit unique** est le commit SQLite (ADR-0016).

Attacher un lot (un seul écrivain par index) :

1. **Valider et faire la recette.** Aucun état n'est modifié à cette étape.
2. **Écrire le segment** dans `segments/tmp-<id>/`, faire un fsync, puis le renommer en `segments/<id>/`. Il reste invisible tant que SQLite ne le référence pas.
3. **Transaction SQLite** : `batches`, `segments`, `documents`, `passages`, les pierres tombales, `meta.generation = G+1`, `next_iid`. Quand la transaction crée au moins un passage ou pose au moins une pierre tombale, elle écrit aussi `meta.passage_change_generation = G+1` ; une transaction qui n'en fait ni l'un ni l'autre la laisse telle quelle (ADR-0088). **COMMIT ← point de commit.**
4. **tantivy** : ajouter les nouveaux passages, supprimer les iid tombés, faire un commit avec une charge utile égale à **la génération dont le texte est indexé** (`G+1`), puis recharger le lecteur. Un patch de métadonnées ne produit aucun commit tantivy (ADR-0088).
5. **Écrire** `manifests/<G+1>.json`.
6. **Construire le nouvel instantané de lecture** (bitmaps en copie sur écriture, et table dérivée `iid → ordinal de document` mise à jour à partir du delta du commit), **ouvrir les lecteurs manquants** des segments de `G+1` en réutilisant ceux qui restent, **hors** du verrou d'écriture de `Published`, puis **publier ensemble** instantané, configuration et lecteurs (ADR-0126). Une génération servie est une génération publiée avec ses lecteurs : aucune requête ne voit `G+1` sans eux.

Modifier des métadonnées : étapes 3, 5 et 6. Supprimer seulement : étapes 3, 4 (suppressions), 5 et 6.

**Patch de métadonnées (ADR-0060).** Une mise à jour de champs de document sans ré-encodage ne touche ni le texte, ni les vecteurs, ni les iid, ni le `doc_hash` :

- l'étape 3 écrit la ligne `documents` de chaque document patché — `fields` et `updated_generation = G+1` — et `meta.generation = G+1`. Elle n'écrit ni `segments`, ni `batches`, ni `passages` ;
- l'étape 4 n'a pas lieu : le texte ne change pas, donc tantivy n'est pas touché ;
- l'étape 5 écrit `manifests/<G+1>.json`, qui reprend **les mêmes segments que G** : un patch ne crée aucun segment ;
- l'étape 6 reconstruit les bitmaps et les colonnes de valeurs en copie sur écriture, puis publie l'instantané, comme pour toute génération (INV-02, INV-03). Un patch ne crée aucun segment : il **n'ouvre aucun lecteur** et republie ceux de G avec l'instantané de `G+1` (ADR-0126).

Une génération n'est créée que si au moins un document change réellement : un patch dont tous les documents sont inchangés laisse la génération à G, n'écrit aucun manifeste et ne publie aucun instantané.

**Reprise au démarrage**, pour chaque index. Elle n'a lieu qu'à l'ouverture en **écriture** : une ouverture en lecture n'exécute aucune des suppressions ni des réécritures décrites ici, si bien qu'un `tmp-*` ou un manifeste absent y subsiste jusqu'à la prochaine ouverture en écriture (ADR-0116).

- Lire `CURRENT_EPOCH`, ouvrir SQLite et lire la génération G.
- Supprimer `segments/tmp-*` et tout dossier de segment absent de la table `segments`.
- Supprimer les `tmp-*` résiduels du dossier de l'index (un `tmp-CURRENT_EPOCH` laissé par une création interrompue) et du dossier `manifests/`. La reprise ne touche pas au dossier `epochs/` : un dossier de transit `epochs/tmp-*`, laissé par une compaction ou une restauration interrompue, y reste, inerte, et se supprime à la main ou par l'opération suivante qui vise ce numéro d'époque (ADR-0065).
- Supprimer les dossiers `online-*` résiduels de `<data>/tmp/` : ce sont les lots internes du mode en ligne, qu'un garde n'a pas supprimés (ADR-0055). Un lot n'est résiduel que si son verrou de présence, `<data>/tmp/online-<batch_id>.lock`, peut être pris : le nettoyage ouvre ce fichier en lecture-écriture avec création, tente un verrou exclusif avec `try_lock`, et ne supprime le dossier puis le verrou qu'en cas de succès. Si le verrou est déjà tenu, un écrivain tient le lot et il est laissé en place. Toute autre erreur de verrou (système de fichiers sans verrou, montage réseau) ne supprime rien et est journalisée : la règle est asymétrique à dessein, car un résidu qui s'accumule est un coût alors qu'une suppression de lot vivant est une panne (ADR-0056). Ce nettoyage n'efface rien de plus large que `<data>/tmp/` et ne s'exécute qu'à l'ouverture en écriture.
- Supprimer les dossiers `deleted-*` de `<data>/tmp/` : ce sont les index qu'un job `delete_index` a renommés puis effacés, et qu'il a retirés du registre (ADR-0105, ADR-0150). Un dossier qui reste vient d'une panne entre le renommage et la fin de la suppression : il n'est plus référencé par aucun index, et aucun job ne peut le reprendre (tout job `running` passe à `failed` au démarrage, ADR-0103). Le nettoyage n'a pas besoin de verrou, le renommage ayant déjà retiré l'index du disque des index vivants (ADR-0105).
- Comparer la charge utile du dernier commit tantivy (Gt) et `meta.passage_change_generation` (M) à G, **à l'ouverture en écriture seulement** (ADR-0087, ADR-0088) :
  - **Gt < G avec M ≤ Gt** : aucun rattrapage ni commit tantivy, le pool et les textes de G étant identiques à ceux de Gt (ADR-0088) ;
  - **Gt < G avec M > Gt** : ré-indexer les passages créés après Gt et supprimer ceux morts après Gt ;
  - **Gt > G** : incohérence, reconstruire tout le lexical depuis SQLite.
  - Si la colonne `meta.passage_change_generation` manque, elle est ajoutée par `ALTER TABLE meta ADD COLUMN`, puis M est calculé une fois par époque — `max(created_generation)` et `max(dead_since_gen)` sur `passages`, `0` si la table est vide — et écrit. Cela ne crée ni génération ni manifeste, et se paie une fois par époque, avant la comparaison de reprise et avant la publication de l'instantané (ADR-0088).
  - Une **charge utile non décimale**, un `meta.json` ou un segment que tantivy n'ouvre pas, un dossier `lexical/` qu'il n'ouvre pas, ou un M incohérent (`M > G`) sont un **état indécidable** : ils sont traités comme un dossier absent et empruntent le chemin de `Gt > G` — `remove_index` puis reconstruction — avec une ligne de journal qui nomme l'époque, le cas et le message d'origine. Aucune génération nouvelle, aucun changement du manifeste, aucune erreur (ADR-0088).
  - Comparer la **chaîne d'analyse** enregistrée dans la charge utile du dernier commit tantivy — `lexical.language`, `lexical.positions` et `lexical.identifiers` — à celle d'`index.json` (ADR-0106, ADR-0148). Une chaîne différente est un état indécidable pour la branche lexicale et emprunte le même chemin : reconstruction avant que l'index ne soit servi, avec une ligne de journal qui nomme l'époque et les deux chaînes. La charge utile du commit est en **version 3** et nomme toujours les trois champs. Une charge utile de **version 1 ou 2** se lit **champ par champ** : `language` et `positions` se lisent comme auparavant — une charge utile sans chaîne est lue comme construite avec la chaîne d'`index.json` et ne force aucune reconstruction —, et `identifiers` absent vaut `"none"`. Un index 1.0 n'est donc jamais reconstruit pour ce champ, et un index où `lexical.identifiers` vaut `"v1"` l'est toujours (ADR-0148, décision 7).
  - À l'ouverture en **lecture seule**, aucune comparaison n'a lieu, et rien n'est écrit : pas de `ALTER TABLE`, aucune complétion de M. Le moteur n'ouvre aucun `IndexWriter`, ne commite rien et ne supprime rien sous `lexical/`. Un lecteur tantivy est ouvert si **M ≤ Gt ≤ G** ; une colonne M absente réduit le critère à `Gt = G` et ne l'élargit jamais. Sinon l'instantané n'a pas de lecteur lexical et la branche lexicale est refusée en `overloaded` (503) avec un message qui nomme l'état constaté — retard, avance, état non certifié, lexical illisible, ou chaîne d'analyse différente de celle d'`index.json` (ADR-0106) — sans dégradation silencieuse de `hybrid` vers le dense ; le mode `dense` continue de servir la génération G. Un `lexical/` illisible ne fait pas échouer l'ouverture : elle journalise le cas et publie l'instantané sans lecteur lexical. La réparation appartient à la prochaine ouverture en écriture, qui répare avant de publier son instantané (ADR-0087, ADR-0088).
- Écrire le manifeste G s'il manque.
- Reconstruire `codes.bin` des segments où il manque, depuis les `vectors.*` du segment, et le persister par fichier temporaire, fsync et renommage (ADR-0069). Un fichier absent n'est pas une erreur ; un fichier de longueur fausse en est une (`Internal`, fichier nommé). La reconstruction ne crée ni génération ni époque. Elle n'a lieu qu'à l'ouverture en **écriture** : un segment ouvert en lecture seule construit les codes manquants en RAM et n'écrit rien dans l'époque. `lexical/` suit la règle inverse pour une charge utile ou un dossier illisible : l'état est indécidable, donc il est reconstruit à l'ouverture en écriture au lieu d'être refusé, parce que la charge utile est l'unique état de l'index, que le format appartient à tantivy et qu'un refus rendrait l'index non ouvrable pour écrire (ADR-0088).
- Construire les bitmaps, ou charger le cache estampillé G.
- Ouvrir les lecteurs des segments de G et le pool de charges utiles de l'époque : un processus neuf n'en a aucun, et le remplissage a lieu avant la publication (ADR-0126).
- Publier l'instantané avec ses lecteurs.

Invariants concernés : **INV-03** (une génération est visible entièrement ou pas du tout) et **INV-04** (au redémarrage, l'état est la dernière génération commitée).

## Concurrence

- **Un écrivain par index** : une tâche tokio avec une file bornée. Les écritures d'un index sont sérialisées ; les lectures ne sont jamais bloquées (**INV-02**).
- **Un seul processus écrivain pour un index donné.** Aucune commande d'écriture de la CLI ne s'exécute sur un index servi par une instance en service : on arrête le serveur d'abord, comme pour `snapshot` et `restore`. Les commandes de lecture (`search`, `inspect`, `export`, `stats`) restent permises à côté d'un serveur en service. La règle est vérifiée par le verrou d'écrivain décrit au point suivant (ADR-0116 ; `stats` ajoutée par ADR-0124, décision 13).
- **Verrou d'écrivain par index.** Un fichier `<dossier de l'index>/WRITER_LOCK` est pris avec `std::fs::File::try_lock`, exclusif et non bloquant, après la vérification d'identité d'ADR-0056 : un fichier recréé entre l'ouverture et le verrouillage ne doit pas donner deux verrous. Le serveur le prend à l'ouverture de chaque index, au démarrage comme à la création par l'API, le tient tant qu'il sert l'index et le relâche à la suppression de l'index. Chaque commande de la CLI qui ouvre un index existant en écriture le prend pour toute sa durée. S'il est déjà tenu, la commande est refusée immédiatement, sans attente, en `503 overloaded` : le message nomme l'index et dit qu'un autre processus l'écrit, sans chemin du serveur (ADR-0101). Le noyau relâche le verrou à la mort du processus. Les commandes de lecture ne le prennent pas. Le fichier n'appartient à aucune époque : il est exclu de l'inventaire d'époque, des instantanés et des exports (ADR-0116).
- **Cohérence de l'époque avant commit.** Avant tout commit — attache, lot en ligne, patch, compaction suivante —, le magasin vérifie que `CURRENT_EPOCH` nomme bien son époque ; s'il en diffère, il refuse en `internal`, sans rien écrire, et la cause est journalisée. Le coût est une lecture de fichier par commit, marginale devant le commit lui-même (ADR-0108, MES-15).
- **Registre d'index mutable.** Le serveur tient en mémoire la liste des index ouverts. `POST /v1/indexes` y inscrit un index créé à chaud, et le job `delete_index` l'en retire, sans redémarrage. La création est sérialisée par un verrou d'instance — une à la fois —, et ne bloque jamais une lecture. Une requête en vol sur un index retiré finit sur l'instantané qu'elle tient (ADR-0105). Le registre n'est publié qu'à la fin du chargement : jusque-là, les routes qui le lisent rendent `503 overloaded` avec le message fixe « the server is starting », parce que les index sont sur disque mais ne sont pas encore ouverts (ADR-0146).
- **La portée de cette règle est l'index, pas la racine de données.** `<data>/tmp/` est commun à tous les index d'une racine : deux index distincts y ont chacun un écrivain légitime, et l'ingestion en ligne peut donc s'y dérouler en parallèle. Ce qui arbitre ces rencontres n'est pas la règle « un écrivain par index », mais le **verrou de présence** du lot en ligne (ADR-0056) : l'ingestion prend un verrou exclusif sur `<data>/tmp/online-<batch_id>.lock` avant de créer le dossier du lot et le tient jusqu'après `attach`. Si le verrou est déjà tenu, l'ingestion échoue en `overloaded` sans rien créer ; elle ne détruit ni ne bloque un lot qu'un autre processus tient.
- **Chaque requête prend un `Arc<Snapshot>` au départ.** L'instantané contient les segments (fp16 en mmap, codes en RAM), les bitmaps, les colonnes de valeurs, la table dérivée `iid → ordinal de document`, le `Searcher` tantivy et la génération.
- **Lecteurs denses en cache et publiés.** Les lecteurs de segments et le pool de charges utiles de l'époque sont ouverts au remplissage, publiés avec l'instantané et partagés par les requêtes de la génération (ADR-0126). Une requête n'ouvre aucun lecteur : elle compose son `DenseSearcher` avec ce qui est déjà ouvert. Le cache ne garde que les lecteurs de la génération publiée ; un lecteur lâché à une publication vit tant que la dernière requête qui le tient n'a pas fini, par comptage de références, et ne tient aucune `EpochLease`.
- **Libération.** Un instantané est libéré quand son dernier lecteur se termine. Les fichiers d'une époque supprimée ne sont effacés qu'après.
- **Payloads.** Les textes et champs des résultats viennent d'un pool de connexions SQLite en lecture (WAL).
  - Limite connue : les champs d'un document peuvent refléter une génération plus récente que celle utilisée pour filtrer. Deux causes produisent cet écart, toutes deux acceptées : une modification de métadonnées, et la suppression du document, dont la ligne `documents` a alors disparu (ADR-0041). Dans ce second cas, le résultat est rendu avec son texte et ses champs de passage ; ses champs de document sont absents du résultat, sans marqueur et sans erreur (ADR-0043).
  - Textes et vecteurs sont immuables pour un iid donné.
- **Calcul.** Les scans tournent sur un pool rayon dédié, jamais sur les threads tokio.

## Suppressions, pierres tombales et compaction (option B, ADR-0006)

| Changement | Exemple du projet pilote | Action | GPU | Nouvel iid |
|---|---|---|---|---|
| Nouveau document | nouvel arrêt | ajout de passages | oui (producteur) | oui |
| Texte modifié (`doc_hash` différent) | article modifié | pierres tombales sur les anciens passages, ajout des nouveaux | oui (producteur) | oui |
| Republication identique (`doc_hash` égal) | ~1 230 par nuit | rien, sauf les champs de document s'ils diffèrent | non | non |
| Métadonnée seule | changement de champ | mise à jour du champ et des bitmaps | non | non |
| Suppression | ~220 par nuit | pierres tombales | non | — |

- Une pierre tombale fixe `dead_since_gen`. Le passage sort de la bitmap des vivants, donc du pool : **aucun résultat ne manque** à cause d'une suppression.
- Ce que coûtent les morts :
  - de l'espace : codes en RAM, vecteurs sur disque ;
  - des statistiques BM25 légèrement faussées ;
  - un rangement physique qui se dégrade.
- **Compaction** : déclenchée quand le ratio de morts atteint `compaction.dead_ratio` (0,10 par défaut), ou à la main.
  Depuis la 1.2.1 (ticket 01 du projet client, ADR-0167), le serveur la déclenche lui-même : après chaque job réussi d'un index, sauf une compaction et une suppression d'index, l'écrivain relit les comptes publiés et, si le ratio de morts atteint le seuil, met en file un job `compact` ordinaire, visible dans `GET /v1/jobs`, exécuté après les jobs déjà en file. Il n'en met pas un second si une compaction attend déjà. Un seuil au-dessus de 1 n'est jamais atteint : c'est la façon de désactiver le déclenchement automatique d'un index. La CLI ne déclenche rien d'elle-même : `crible compact` reste un geste explicite.
  1. Suspendre l'écrivain. Les écritures attendent dans la file, les lectures continuent (ADR-0017).
  2. Lire les passages vivants de l'instantané courant, triés par (`cluster_by`, `doc_id`, `ord`).
  3. Écrire l'époque E+1 :
     - des segments d'au plus 1 M passages ;
     - un nouveau SQLite (documents, passages renumérotés, historique `batches` conservé pour l'idempotence) ;
     - tantivy reconstruit depuis le texte ;
     - les codes binaires.
  4. Vérifier : comptes, checksums, et équivalence d'un échantillon de requêtes (**INV-09**).
  5. Écrire `CURRENT_EPOCH ← E+1` (tmp puis rename). C'est le point de bascule ; la génération passe à G+1.
  6. **Ouvrir les lecteurs de l'époque E+1** (aucun segment n'est réutilisable), publier l'instantané avec eux, relancer l'écrivain, puis supprimer l'époque E quand plus aucun instantané ne la tient (ADR-0126).
- **Échec après la bascule.** Un échec entre l'écriture de `CURRENT_EPOCH` (étape 5) et la publication (étape 6) laisse le magasin en mémoire sur E alors que le pointeur nomme E+1 : la garde de « Concurrence » refuse alors tout commit, au lieu d'écrire des générations que la réouverture ne verrait plus. Dans le serveur, un job `compact` qui échoue fait abandonner son magasin à l'écrivain de l'index, qui rouvre l'index depuis le disque par la reprise (« Reprise au démarrage »), ouvre les lecteurs de la génération rouverte et republie l'instantané avec eux avant le job suivant (ADR-0126) ; si la réouverture échoue, l'index reste servi en lecture sur son dernier instantané et les jobs suivants échouent en `internal` jusqu'au redémarrage, avec une seule ligne `error`. En CLI, un processus par commande rend la réouverture implicite (ADR-0108).
- La compaction ne demande aucun GPU, mais il faut temporairement deux fois l'espace disque.
- Pour le projet pilote, avec ~1 % de passages morts par mois, elle sert surtout après les campagnes de ré-encodage.

## Restauration d'un instantané (ADR-0065)

`crible restore` est **hors ligne**, comme `crible snapshot` : l'opérateur arrête le serveur, et aucun verrou inter-processus n'est ajouté (même règle d'exploitation que `crible patch`, ADR-0038). La commande n'encode rien, ne charge pas le modèle et ne fait aucune recette.

1. **Contrôler l'instantané** : `snapshot.json` présent, `format_version` connu, chaque fichier listé présent avec sa taille et son blake3, aucun fichier non listé (ADR-0064). Un écart est refusé en `invalid_request`, avant toute écriture.
2. **Contrôler la cible** : le nom de l'index vient de `snapshot.json`. Un index absent est créé depuis l'`index.json` de l'instantané, avec l'époque initiale d'une création et la génération G. Un index existant doit porter un `index.json` **identique** ; sinon le refus nomme le réglage divergent. Une cible à une génération supérieure à G est acceptée : c'est le retour arrière voulu.
3. **Écrire l'époque E+1** : la copie va dans `epochs/tmp-<E+1>/`, puis fsync et renommage vers `epochs/<E+1>/`, comme pour la compaction. Un dossier de transit ou une époque E+1 déjà présents sont supprimés avant l'écriture. `meta.epoch` de la base copiée et `manifests/<G>.json` reçoivent le numéro E+1.
4. **Basculer** : `CURRENT_EPOCH ← E+1` en dernier, tmp puis renommage. Une panne avant cette écriture laisse l'index cible intact (INV-03, INV-04).

La **génération reste G** : une restauration ne l'incrémente pas, c'est ce qui satisfait « une restauration redonne la génération ». L'époque est copiée en entier, donc les iid sont conservés et restent denses : aucun renumérotage, et les résultats sont identiques sans reconstruction. Les `segment.json` ne sont pas réécrits — leur `generation` et leur `batch_id` disent la provenance du segment, comme pour une compaction. Seuls `meta.epoch`, le manifeste de G et `CURRENT_EPOCH` changent. Le couple (époque, génération) n'est donc pas monotone dans ses deux composantes.

**L'époque remplacée n'est pas supprimée** : elle reste sur disque, le rapport la nomme, et elle se supprime à la main. Dès qu'une écriture a suivi la prise de l'instantané, elle contient des passages qu'aucune copie valide ne porte ; `reclaim_epochs` la détruirait, ce qui violerait INV-14 (ADR-0065).

## Mémoire : ce qui est en RAM

**Règle : ce qui est parcouru en entier à chaque requête est en RAM ; ce qui est lu seulement pour quelques candidats reste sur disque (mmap).**

| Pièce | Où | Ordre de grandeur pour le projet pilote (valeurs calculées pour 8,58 M passages à la conception ; à 9 600 105 à l'import du 2026-11-06, environ 12 % de plus ; × 768) |
|---|---|---|
| Codes binaires | RAM, chargés en mémoire (pas en mmap, pour ne pas être évincés) | 0,82 Go |
| Bitmaps (keyword, bool, vivants) | RAM | quelques Mo à ~50 Mo |
| Table dérivée `iid → ordinal de document` | RAM, construite avec l'index de filtres à l'ouverture | 4 octets par passage, au moins 36,6 Mio pour 9 600 105 passages vivants |
| Colonnes de valeurs (nombres, dates) | RAM | ~34 Mo par champ date (`i32`) |
| Modèle ONNX fp32 | RAM, chargé au premier usage (une requête suffit) | plus d'1 Go |
| Modèle ONNX INT8 | RAM, chargé seulement si `query_precision = "int8"` (comparaison, repli, diagnostic) | ~0,3 Go |
| Vecteurs de référence fp16 | disque, mmap | 13,2 Go |
| SQLite (texte zstd, champs) | disque | ~4 à 5 Go (estimation) |
| tantivy | disque, mmap | à mesurer (MES-06) |

La table dérivée `iid → ordinal de document` sert au compte de documents distincts de la route de facettes (ADR-0154). Elle est construite avec l'index de filtres à l'ouverture, tenue à chaque génération qui change des passages ou des documents à partir du delta du commit, et vit dans l'instantané à côté des filtres. Elle n'est **jamais écrite** : aucun fichier, aucun `format_version`, aucune migration, aucune entrée dans un instantané ou un export. Sa mémoire entre dans `filter_memory_bytes` de `state.sizes`, et MES-18 en relève le coût réel.

Le minimum incompressible est d'environ 1,2 Go quand seule la session INT8 est chargée ; une instance qui sert des requêtes charge la session fp32 (plus d'1 Gio) dès la première requête, et son minimum passe donc à environ 2,0 Go (ADR-0052). À cela s'ajoute ~34 Mo par champ date. Toute la RAM restante sert de cache au système. Un même modèle n'est chargé qu'une fois par instance : il est partagé par tous les index qui ont la même empreinte.

Les **lecteurs denses en cache** (ADR-0126) ne changent pas cette table : ils gardent des **mmap** des fichiers de vecteurs de la génération publiée, et non une copie en mémoire. Ce qui augmente est le nombre de mappings, de descripteurs et de connexions de lecture ouverts par époque, pas la mémoire possédée. Les codes binaires restent dans l'instantané et ne sont jamais chargés par un lecteur en cache.

Les sessions de l'encodeur sont indexées par `(empreinte du modèle, précision)` et chargées **paresseusement**, chacune au premier usage de sa précision (ADR-0051). Les requêtes étant encodées en **fp32 par défaut** (ADR-0052), une instance qui ne sert que des requêtes ne charge que le fp32 : c'est le budget d'environ 2,0 Go. La session INT8 (~0,3 Go) n'apparaît que si `[encoder].query_precision = "int8"`, pour une comparaison (MES-04) ou un diagnostic. Toute session chargée est **gardée jusqu'à l'arrêt de l'instance** : une instance qui a fait une recette ou servi des requêtes INT8 porte donc les deux sessions.

## Évolutions prévues hors v1

- **Partitionnement IVF** par segment, quand un index dépasse ~30 M passages.
- **Fusions progressives** de segments (option C), si la compaction complète devient trop longue.
- **Rerank distant**, comme étape optionnelle après la fusion.
- **Écritures pendant la compaction**, grâce à un journal de rejeu.
