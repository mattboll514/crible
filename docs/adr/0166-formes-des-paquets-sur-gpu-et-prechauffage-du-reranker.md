# ADR-0166 — Formes des paquets sur GPU et préchauffage du reranker

- **Statut** : Accepté (accepté par anticipation par le propriétaire le 2026-12-14, sa réponse : « pour tout les ADR a ecrire considere qu'ils sont accepté par anticiaption »)
- **Date** : 2026-12-14 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), essai `ESSAYER-ONNX-CUDA-SUR-SPARK` de la version 1.2.0
- **Remplace** : — (complète ADR-0163, décision 2, et ADR-0164, décision 5, sans modifier leur corps)

## Contexte

ADR-0163 encode les passages par paquets de 32 au plus ; ADR-0164 reclasse par paquets de 16 au
plus, triés par longueur. L'essai du 2026-12-14 sur le DGX Spark (CUDA Plugin EP 0.3.0, ONNX
Runtime 1.31.0, conteneur de dev, GPU au repos) a montré deux défauts que ces règles ne couvrent pas.

**Reranker (LightOn-rerank-PW-0.8B, fp16).**

- Le débit établi est d'environ **24 000 jetons par seconde**, quelle que soit la taille du paquet
  (22 ms pour 1 × 512 jetons, 84 ms pour 4 × 512, 340 ms pour 16 × 512).
- Le **premier passage d'une forme nouvelle** `(paquet, longueur)` coûte jusqu'à 2,8 s.
- Une fois qu'un paquet de **plus de 8 192 jetons** est passé (16 × 768), **chaque changement de
  forme** reste lent, de 0,5 à 3 s, sans retour à la normale. Ni le motif mémoire, ni la stratégie
  de l'arène, ni les opérateurs réglables n'y changent rien.
- Avec des longueurs arrondies au multiple de 128 (128 à 768), des paquets de 1, 2, 4, 8 ou 16, et
  au plus 8 192 jetons par paquet, les **28 formes** se préchauffent en **8,2 s**, puis aucun appel
  n'est lent : trois cycles complets, puis 60 appels dans un ordre aléatoire.

**Encodeur (mDenseOn, fp32).**

- Sur 80 paquets de formes aléatoires (1 à 32 textes, 20 à 1 100 jetons), le débit est d'environ
  15 000 jetons par seconde, sans dégradation au second passage.
- Un paquet de **4 × 8 192** jetons rend `cudaErrorIllegalAddress`, alors que 1 × 8 192,
  2 × 8 192, 4 × 4 096 et 8 × 2 048 passent. Le seuil est compatible avec un débordement d'un
  index 32 bits dans l'attention (4 × 12 têtes × 8 192² > 2³¹). Une telle erreur corrompt le
  contexte CUDA du processus.
- Le débit baisse avec la longueur, car l'attention est quadratique : environ 18 000 jetons par
  seconde pour 32 × 512, 4 300 pour 4 096, 2 300 pour 8 192.

## Décision

1. **Encodeur** : un paquet de passages compte au plus **32 textes** et au plus **16 384 jetons**
   après remplissage (nombre de textes × longueur du plus long). Un texte plus long que 16 384
   jetons ne peut pas exister (`max_tokens` de mDenseOn vaut 8 192), et un texte de 8 192 jetons
   part au plus avec un autre. Les textes sont triés par longueur avant le découpage en paquets.
2. **Reranker** :
   - la longueur d'une séquence est **arrondie au multiple de 128 supérieur**, de 128 à 768 ; avec
     une requête coupée à 128 jetons, un passage coupé à 512 et une invite d'environ 70 jetons, une
     séquence ne dépasse jamais 768 ;
   - un paquet compte **1, 2, 4, 8 ou 16** séquences, et au plus **8 192 jetons** après
     remplissage ; les lignes de remplissage d'un paquet incomplet ne sont pas comptées dans les
     scores ;
   - au chargement, le reranker joue **une fois chacune des 28 formes** permises, avant que
     l'instance ne se déclare prête (`/ready`, ADR-0099). Le temps de ce préchauffage est écrit
     dans le journal de démarrage.
3. Ces bornes sont des **constantes** du code, chacune commentée avec sa raison et cet ADR. Une
   autre machine ou une autre version du plugin les remesure par MES-19 avant de les changer.

## Conséquences

- **Positives** :
  - La latence d'un reclassement ne dépend plus de l'historique des formes déjà vues.
  - L'encodeur évite une forme qui fait tomber le contexte CUDA.
- **Négatives / coûts** :
  - Environ 8 s de plus au démarrage de l'image CUDA quand `[reranker]` est configuré.
  - Le remplissage au multiple de 128 coûte jusqu'à 127 jetons par séquence, soit environ 20 %
    du calcul pour des séquences courtes.
- **À surveiller** :
  - Une montée du plugin CUDA ou d'ONNX Runtime peut corriger ces défauts ou en créer d'autres :
    rejouer l'essai des formes (`tools/` de MES-19) avant de changer de version.
  - Les causes ne sont pas établies ; elles sont à signaler en amont si elles persistent.

## Alternatives écartées

| Alternative | Pourquoi écartée |
|---|---|
| Une seule forme fixe (16 × 768) pour le reranker | Le premier essai montre que cette forme dégrade tous les changements suivants ; et elle coûte 3 fois plus pour des passages courts |
| Préchauffer à la volée, à la première requête de chaque forme | Des premières requêtes à 3 s, sans borne sur leur nombre |
| Recréer la session après un `cudaErrorIllegalAddress` | Un contexte CUDA corrompu ne se répare pas sans redémarrer le processus ; mieux vaut ne pas produire la forme |
| Une clé de configuration par borne | Pas de configuration pour une valeur fixe (règle d'or 12) |

## Références

- ADR-0099, ADR-0162, ADR-0163, ADR-0164 ; MES-19.
- `docs/suivi.md`, section « Version 1.2.0 — image CUDA et reranker ».
