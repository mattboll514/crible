# ADR-0164 — Reranker LightOn-rerank-PW, exporté en ONNX et servi sur CUDA

- **Statut** : Accepté (accepté par anticipation par le propriétaire le 2026-12-14, sa réponse : « pour tout les ADR a ecrire considere qu'ils sont accepté par anticiaption » ; choix du modèle validé le même jour : « ok parfait »)
- **Date** : 2026-12-14 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), version 1.2.0
- **Remplace** : — (ADR-0001 reste intact : la recherche reste dense seule, sans interaction tardive)

## Contexte

Le propriétaire veut, dans l'image CUDA seulement (ADR-0162), un reranker de **LightOn** appliqué
après la recherche, sur les N premiers résultats. Il demande de justifier le choix par la langue
française, la taille et le moteur d'exécution sur CUDA.

Inventaire des modèles de l'organisation `lightonai` sur Hugging Face au 2026-12-14 :

- Les seuls **rerankers** sont la famille **LightOn-rerank**, publiée le 2026-07-08 sous licence
  Apache-2.0, en deux variantes et trois tailles :
  - **PW** (*pointwise*) : chaque passage reçoit un score en une passe, le logit de « Yes » moins
    celui de « No » à la dernière position ;
  - **LW** (*listwise*) : quatre passages par invite, le modèle **génère** une permutation, et une
    fenêtre glissante de pas 2 couvre une liste plus longue ;
  - 0,8 Md, 2,2 Md et 4,5 Md de paramètres, tous bâtis sur **Qwen3.5**, un modèle hybride qui
    alterne couches d'attention linéaire (*Gated DeltaNet*) et couches d'attention complète.
- Ces rerankers sont **entraînés en anglais seulement**. Leur carte indique que le français marche
  sans entraînement dédié, un peu en dessous de l'anglais (ViDoRe V3 : 61,31 en français contre
  64,01 en anglais pour LW-2B).
- Sur du texte (BEIR, 13 jeux, premier étage BM25) : PW-0.8B obtient 47,57 de moyenne, PW-2B
  49,13 sur les 11 jeux propres, LW-2B 47,78.
- Les autres modèles de LightOn sont des encodeurs (DenseOn, mDenseOn) et des ColBERT
  (GTE-ModernColBERT, ColBERT-Zero, Agent-ModernColBERT), **anglais**, et à interaction tardive
  (ADR-0001).
- Aucun export ONNX n'est publié pour LightOn-rerank. ONNX Runtime 1.31 porte l'opérateur
  contribué `com.microsoft.GatedDeltaNet`, et le générateur de modèles d'`onnxruntime-genai`
  (0.19.0) sait exporter Qwen3.5 vers CUDA, avec l'option `exclude_lm_head` qui rend les états
  cachés au lieu des logits du vocabulaire (248 000 entrées).

## Décision

1. **Modèle par défaut : `lightonai/LightOn-rerank-PW-0.8B`.**
   - **PW plutôt que LW** : un score par passage en une seule passe, sans génération, ce qui
     s'exporte en ONNX et se traite par paquets. LW génère une permutation par fenêtre de 4, soit
     environ 49 générations successives pour 100 candidats, et ne rend pas de score.
   - **0,8 Md plutôt que 2,2 Md** : la latence sur un GPU partagé. Pour 100 candidats d'environ
     400 jetons, PW-2B coûte environ 2,6 fois plus de calcul.
   - **PW-2B est mesuré dans la même campagne (MES-19)**, avec le même export. Le format de modèle
     ne distingue pas les tailles : changer de modèle est un changement de dossier.
   - Le français n'est servi qu'**en transfert** ; MES-19 en mesure l'effet réel sur les questions
     du projet pilote.
2. **Export** : le générateur d'`onnxruntime-genai` 0.19.0, en fp16, pour le fournisseur CUDA,
   avec `exclude_lm_head=true`. Crible calcule lui-même le score :
   `score = h · (W[Yes] − W[No])`, où `h` est l'état caché final (après la normalisation finale) de
   la dernière position réelle, et `W` la matrice de sortie du modèle (lignes 9175 et 2665). Le
   vecteur `W[Yes] − W[No]` est un fichier du dossier du modèle, en fp32 petit-boutiste.
   - L'export est écrit par un outil du dépôt (`tools/export_reranker.py`), qui épingle ses
     versions et vérifie la fidélité de l'export (décision 6).
3. **Invite** : le gabarit de la carte du modèle, recopié tel quel. Message système « Judge whether
   the document is relevant to the query. Answer Yes or No. », message utilisateur « Given a query,
   determine if the document is relevant. The query is: {query}\n\nDocument: {doc} », gabarit de
   conversation de Qwen3.5 avec l'invite de génération et sans raisonnement. L'outil d'export rend
   ce gabarit en deux chaînes fixes, un préfixe et un suffixe autour de `{query}` et de `{doc}`,
   écrites dans `model.json` : Crible n'interprète aucun gabarit Jinja.
4. **Dossier du modèle** : `model.json` de nature `reranker`, avec `name`, `hf_id`, `revision`, le
   graphe ONNX et ses données externes, le tokenizer, le vecteur de score, le gabarit, et les
   empreintes BLAKE3 de chaque fichier, vérifiées au chargement comme pour l'encodeur.
5. **Exécution** :
   - **CUDA seulement** : le reranker ne se charge qu'avec `[encoder].device = "cuda"` ; il n'y a
     pas de reranker sur le processeur (un modèle de 0,8 Md sur 100 passages y prendrait plusieurs
     secondes).
   - Une **session ONNX Runtime unique**, chargée au démarrage si `[reranker]` est configuré,
     sans cache d'état (`past_*` vides) : une seule passe de préremplissage par paquet.
   - **Remplissage à droite** et lecture de `h` à la dernière position réelle de chaque séquence.
     Le modèle est causal, y compris ses couches d'attention linéaire : les jetons de remplissage
     qui suivent ne changent pas les états des positions réelles.
   - **Troncature** : le passage est coupé à **512 jetons**, la requête à **128**, avant la mise en
     forme ; l'invite elle-même n'est jamais coupée.
   - **Paquets** de 16 candidats au plus, triés par longueur. Ces trois valeurs sont des constantes
     tant que MES-19 ne demande pas de les régler.
6. **Fidélité de l'export** : sur au moins 50 paires (requête française, passage du projet pilote), les
   scores ONNX sur GPU et ceux de `transformers` (référence en fp32 sur processeur) doivent avoir
   une corrélation de Spearman ≥ **0,99**, et le même premier passage pour chaque requête de
   10 candidats. L'outil d'export écrit ce contrôle dans `parity.json`, comme pour l'encodeur
   (MES-04).

## Conséquences

- **Positives** :
  - Un reranker dans le même processus que la recherche, sans service à côté ni Python dans
    l'image.
  - Le même cœur ONNX Runtime que l'encodeur (ADR-0162).
- **Négatives / coûts** :
  - Un modèle entraîné en anglais sur des questions juridiques françaises : son gain n'est connu
    que par MES-19.
  - Un export qui dépend d'opérateurs contribués récents (`GatedDeltaNet`) et d'une version précise
    du générateur ; une montée d'ONNX Runtime peut demander un nouvel export.
- **À surveiller** :
  - Le gain de rappel@10 et de MRR par mode dans MES-19. S'il est nul ou négatif en français, le
    reranker n'a pas sa place, et un modèle multilingue d'un autre éditeur demandera un nouvel ADR.
  - La latence p95 avec 100 candidats, sur un GPU partagé avec d'autres modèles.

## Alternatives écartées

| Alternative | Pourquoi écartée |
|---|---|
| LightOn-rerank-LW (0,8 à 4 Md) | Générative, fenêtres successives, pas de score, export ONNX avec boucle de décodage |
| LightOn-rerank-PW-2B ou PW-4B par défaut | 2,6 à 5 fois le calcul de PW-0.8B ; PW-2B est mesuré, et changer de modèle ne demande pas de code |
| ColBERT de LightOn (GTE-ModernColBERT, ColBERT-Zero) | Anglais ; interaction tardive, écartée par ADR-0001 |
| vLLM dans un conteneur à côté | Un second service, Python, une image de plus de 20 Go. Reste le repli si l'export ONNX échoue |
| Export par `torch.onnx` avec la tête complète | Logits sur 248 000 entrées par position : des Go de sortie pour 100 candidats |
| Rerankers français d'autres éditeurs (CamemBERT, mMiniLM) | Le propriétaire demande un modèle de LightOn |

## Complément du 2026-12-15 (MES-19)

Une confirmation, sans changement de la décision ci-dessus.

**Statut du complément** : décision du propriétaire du 2026-12-15 (« on va rester sur le 0.8B »).

**Constat.** MES-19 mesure PW-0.8B et PW-2B sur le DGX Spark, sur les 145 questions de l'extrait du projet pilote. À N = 50, les deux ont le même rappel@10 en dense (0,903) et en hybride (0,938), et PW-2B fait un peu moins bien en lexical (0,931 contre 0,938). PW-2B coûte 1,8 fois plus au p50 (2,5 s contre 1,4 s sur `decisions`), et son p95 est près de deux fois plus haut. L'export de PW-2B par `tools/export_reranker.py` passe le contrôle de la décision 6 (Spearman 0,99966, même premier passage pour 8 requêtes sur 8).

**Décision.** **PW-0.8B reste le modèle par défaut** (décision 1). PW-2B reste servable par un changement de dossier, sans code de plus ; il n'est pas recommandé. La série N = 100 de PW-2B n'a pas été mesurée : le propriétaire l'a arrêtée une fois N = 20 et 50 connus.

## Complément du 2026-12-16 (export publié sur Hugging Face)

Une précision sur l'obtention du modèle, sans changement de la décision ci-dessus.

**Statut du complément** : décision du propriétaire du 2026-12-16, qui a publié l'export.

**Constat.** Le propriétaire a publié l'export fp16 de PW-0.8B dans le dépôt public `mattboll/lighton-rerank-pw-0.8b-onnx`, au commit `95a032d77cb0250f47b8b604a7495615076ebdb2`, sous licence Apache-2.0, celle du modèle de LightOn. C'est l'export refait le 2026-12-15 par `tools/export_reranker.py` : les sept fichiers servis (`model.json`, `model.onnx`, `model.onnx.data`, `tokenizer.json`, `score_vector.f32`, `LICENSE`, `README.md`) ont, octet pour octet, le contenu de l'export vérifié (Spearman 0,99997, même premier passage pour 8 requêtes sur 8). `parity.json` n'est pas publié, parce qu'il contient des questions et des passages du projet pilote.

**Décision.** Le dossier du reranker s'obtient **comme celui de mDenseOn** : un téléchargement du dépôt public, **épinglé à un commit**, déposé sous `[paths].models`. Crible ne télécharge rien lui-même : au chargement, il vérifie les empreintes BLAKE3 de `model.json`, comme pour l'encodeur, donc un fichier modifié est refusé.

```sh
hf download mattboll/lighton-rerank-pw-0.8b-onnx \
  --revision 95a032d77cb0250f47b8b604a7495615076ebdb2 \
  --local-dir <models>/lighton-rerank-pw-0.8b
```

`tools/export_reranker.py` reste la façon de **reproduire** l'export et d'en contrôler la fidélité (décision 6), et la seule façon d'obtenir PW-2B, qui n'est pas publié. Une nouvelle publication demande un nouveau commit épinglé ici et dans la documentation.

## Références

- ADR-0001, ADR-0011, ADR-0162, ADR-0163, ADR-0165 ; MES-04 ; MES-19.
- [LightOn-rerank-PW-0.8B](https://huggingface.co/lightonai/LightOn-rerank-PW-0.8B),
  [LightOn-rerank-LW-2B](https://huggingface.co/lightonai/LightOn-rerank-LW-2B).
- [Opérateurs contribués d'ONNX Runtime 1.31.0](https://github.com/microsoft/onnxruntime/blob/v1.31.0/docs/ContribOperators.md).
- [onnxruntime-genai 0.19.0, générateur de modèles](https://github.com/microsoft/onnxruntime-genai/tree/v0.19.0/src/python/py/models).
