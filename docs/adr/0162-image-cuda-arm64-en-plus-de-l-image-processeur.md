# ADR-0162 — Image CUDA arm64 en plus de l'image processeur

- **Statut** : Accepté (accepté par anticipation par le propriétaire le 2026-12-14, sa réponse : « pour tout les ADR a ecrire considere qu'ils sont accepté par anticiaption » ; conception validée le même jour : « ok parfait »)
- **Date** : 2026-12-14 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), version 1.2.0
- **Remplace** : — (amende ADR-0013 sans le remplacer ; complète ADR-0133 et ADR-0161)

## Contexte

Crible est un serveur Rust **sur CPU** (ADR-0013, `docs/01`, `docs/07`). Son image 1.1.0 est
publiée pour `linux/arm64` et `linux/amd64`, avec la bibliothèque processeur d'ONNX Runtime 1.31.0
tirée de la roue PyPI épinglée (ADR-0161).

Le propriétaire a essayé Crible dans le projet CSA-AI, sur un NVIDIA DGX Spark (puce GB10,
aarch64, capacité de calcul 12.1, pilote 580, CUDA 13.0, mémoire unifiée partagée entre le
processeur et le GPU). Tout y tournait sur le processeur : 1 117 passages encodés en 4,9 min, soit
262 ms par passage. Il demande une version 1.2.0 avec une **image CUDA**, qui encode sur le GPU et
porte seule un reranker (ADR-0164). L'image processeur ne change pas.

Faits établis le 2026-12-14 :

- Il n'existe **aucune** roue `onnxruntime-gpu` officielle pour aarch64 avec CUDA 13.
- Microsoft publie depuis 2026 un **CUDA Plugin EP** officiel, un fournisseur d'exécution CUDA
  livré à part et chargé dans une bibliothèque ONNX Runtime ordinaire par l'API des fournisseurs
  en extension (`RegisterExecutionProviderLibrary`, `GetEpDevices`,
  `SessionOptionsAppendExecutionProvider_V2`). Sa version 0.3.0 est appariée à ONNX Runtime
  1.31.0 et existe pour `linux-aarch64` avec CUDA 13
  (`cuda_ep_cuda13_0.3.0_linux-aarch64.tar.gz`, SHA-256
  `d99d667fc6a5f9a5e6f9a5729963b7f0bf013f20bbaa06e945eb49e0877e9458`).
- La bibliothèque de ce paquet porte des noyaux pour `sm_89`, `sm_90a`, `sm_120a` et `sm_121a`
  (`cuobjdump --list-elf`), et ne dépend que de `libcudart`, `libcublas` et `libcublasLt` de CUDA
  13. cuDNN n'est chargé que par les opérateurs qui en ont besoin (convolutions, normalisations
  par lot), absents des modèles de Crible.

## Décision

1. **Une seconde image, CUDA, pour `linux/arm64` seulement**, décrite par `docker/Dockerfile.cuda`.
   L'image processeur et son `docker/Dockerfile` ne changent pas.
2. **Base d'exécution** : `nvidia/cuda:13.0.2-runtime-ubuntu24.04`, sans cuDNN. Le binaire est
   compilé par les mêmes étapes que l'image processeur (`rust:<version>-bookworm`, glibc 2.36),
   qui tourne sur la glibc 2.39 d'Ubuntu 24.04.
3. **ONNX Runtime** : la même bibliothèque processeur 1.31.0, tirée de la même roue PyPI épinglée
   (ADR-0161), plus la bibliothèque `libonnxruntime_providers_cuda.so` du CUDA Plugin EP 0.3.0
   officiel, téléchargée depuis la page de publication de `microsoft/onnxruntime` et vérifiée par
   son SHA-256 avant extraction. La paire « cœur 1.31.0, plugin 0.3.0 » est celle que Microsoft
   apparie : les schémas des opérateurs contribués (`com.microsoft.*`) sont les mêmes.
4. **Option de compilation `cuda`** dans `crible-encode`, `crible-server` et `crible`. L'image
   processeur est compilée sans elle, et son comportement ne change pas. L'image CUDA est compilée
   avec.
5. **Choix du périphérique à l'exécution** : la clé `[encoder].device` vaut `cpu` (défaut) ou
   `cuda`. La bibliothèque du plugin est nommée par la variable d'environnement
   `CRIBLE_CUDA_EP_PATH`, posée par l'image comme `ORT_DYLIB_PATH`.
   - `device = "cuda"` dans un binaire sans l'option `cuda` est une **erreur de démarrage** qui
     nomme la clé.
   - Dans l'image CUDA, un plugin introuvable, un échec d'enregistrement ou l'absence de
     périphérique CUDA est aussi une erreur de démarrage. **Aucun repli silencieux** sur le
     processeur : une instance qui croit servir sur le GPU et tourne sur le CPU n'est pas
     débuggable.
6. **Étiquettes** : `X.Y.Z-cuda` et l'étiquette mobile `:cuda`, sur le modèle de `:cpu`
   (ADR-0133, décision 4). La publication par `publish-image.yml` n'est **pas** décidée ici : elle
   attend une demande du propriétaire. Jusque-là, l'image CUDA se construit sur la machine qui
   l'exécute (`docker build -f docker/Dockerfile.cuda`).
7. **ADR-0013 est amendé, pas remplacé** : l'image processeur reste la référence de Crible et la
   seule image multi-architecture ; l'image CUDA est une option pour une machine qui a un GPU
   NVIDIA. Les documents `docs/01` et `docs/07` le disent.
8. **Mesure** : MES-19 mesure sur le DGX Spark l'encodage, la recherche avec et sans reranker, la
   qualité et la mémoire, contre l'image processeur 1.1.0. Aucune affirmation de performance de
   l'image CUDA sans ce rapport (règle d'or 7).

## Conséquences

- **Positives** :
  - Le même cœur ONNX Runtime que l'image processeur : la crate `ort` et son épinglage ne bougent
    pas.
  - Aucune compilation d'ONNX Runtime depuis les sources.
  - Une image processeur inchangée.
- **Négatives / coûts** :
  - Une image d'environ 3 Go au lieu de 180 Mo, à cause des bibliothèques CUDA.
  - Le plugin est récent (première version en 2026) ; son comportement sur le GB10 n'est connu
    que par MES-19.
  - Une seconde image à construire et à maintenir, sans intégration continue sur GPU.
- **À surveiller** :
  - Une montée d'ONNX Runtime doit monter le plugin à la version appariée (même révision).
  - Si le plugin échoue sur une autre machine (`cudaErrorNoKernelImageForDevice`), compiler ONNX
    Runtime avec CUDA dans une étape de construction, en gardant au moins une architecture
    inférieure à 120 dans la liste (sinon le `dlopen` échoue).

## Alternatives écartées

| Alternative | Pourquoi écartée |
|---|---|
| Compiler ONNX Runtime 1.31.0 avec `--use_cuda` dans l'image | Une à deux heures de compilation sur le Spark à chaque reconstruction, pour un résultat que le plugin officiel fournit déjà. Reste le plan de repli |
| Roues communautaires `onnxruntime-gpu` pour GB10 (1.22 à 1.27) | Non officielles, et d'une autre version que le cœur 1.31.0 de la crate `ort` |
| Base `nvidia/cuda:13.0.2-cudnn-runtime` | cuDNN n'est pas chargé par les modèles de Crible ; l'image grossirait sans gain |
| Image CUDA multi-architecture | Le seul GPU visé est le GB10 (arm64). `amd64` se décidera avec une machine pour la mesurer |
| Repli automatique sur le processeur | Masque une panne ; le choix du périphérique doit se lire dans la configuration et les journaux |

## Complément du 2026-12-16 (publication de l'image CUDA)

Complète la décision 6, qui laissait la publication à une demande du propriétaire.

**Statut du complément** : décision du propriétaire du 2026-12-16 (« Par GitHub Actions »), après la publication de la 1.2.0 processeur.

**Décision.** `publish-image.yml` publie aussi l'image CUDA, à chaque tag `v*` :

1. **Un job `cuda`**, sur le runner natif `ubuntu-24.04-arm` de l'image processeur arm64. La construction ne demande pas de GPU : elle compile le binaire avec l'option `cuda` et télécharge le plugin CUDA, vérifié par son SHA-256 (décision 3). Le job a sa propre portée de cache `type=gha` (`linux-arm64-cuda`). Il ne dépend pas de la construction processeur, et elle ne dépend pas de lui.
2. **Poussée par empreinte, contrôle, puis étiquettes.** L'image est poussée sans étiquette, contrôlée sur le runner, et ne reçoit ses étiquettes qu'après le contrôle, par `docker buildx imagetools create`. Un contrôle raté laisse une empreinte sans étiquette, jamais une étiquette `-cuda` sur une image qui ne démarre pas.
3. **Contrôle sans GPU.** Le runner n'a pas de GPU ; le contrôle couvre ce qui se vérifie sans lui : `crible --version` rend la version du tag ; `device = "cuda"` arrête le démarrage avec une cause qui nomme CUDA (décision 5 : aucun repli silencieux) ; `device = "cpu"` sert `/health`, comme l'image processeur. Il réutilise `docker/crible.demo.toml`, le périphérique surchargé par `CRIBLE_ENCODER__DEVICE` (ADR-0097). Le service sur GPU reste vérifié sur le DGX Spark (MES-19), pas en CI.
4. **Étiquettes** : `<version>-cuda`, et l'étiquette mobile `:cuda`, déplacée selon la règle de `:cpu` (ADR-0133, décision 4) : seulement si le tag est le plus haut tag stable du dépôt. Une pré-version publie `<version>-cuda` et ne déplace pas `:cuda`.
5. **Rattrapage de la 1.2.0.** Le tag `v1.2.0` est antérieur au job `cuda`. L'image `1.2.0-cuda` est publiée par un lancement manuel du workflow sur ce tag (ADR-0133, complément du 2026-12-16), lancé par le propriétaire.

**Conséquence.** Le modèle de reranker reste hors de l'image : il se télécharge depuis Hugging Face (ADR-0164, complément du 2026-12-16).

## Références

- ADR-0013, ADR-0057, ADR-0128, ADR-0133, ADR-0143, ADR-0161 ; `docs/01`, `docs/07`.
- ADR-0163 (encodage sur GPU), ADR-0164 (reranker), ADR-0165 (API du reranker).
- [Publications d'ONNX Runtime, dont `plugin-ep-cuda/v0.3.0`](https://github.com/microsoft/onnxruntime/releases)
- [CUDA Plugin EP, démarrage rapide](https://github.com/microsoft/onnxruntime/blob/plugin-ep-cuda/rel-0.3/docs/cuda_plugin_ep/QUICK_START.md)
