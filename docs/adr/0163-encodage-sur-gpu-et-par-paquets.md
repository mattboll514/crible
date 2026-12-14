# ADR-0163 — Encodage sur GPU et par paquets dans l'image CUDA

- **Statut** : Accepté (accepté par anticipation par le propriétaire le 2026-12-14, sa réponse : « pour tout les ADR a ecrire considere qu'ils sont accepté par anticiaption »)
- **Date** : 2026-12-14 (proposition et acceptation le même jour)
- **Décideurs** : propriétaire
- **Proposé par** : orchestrateur (Claude Code), version 1.2.0
- **Remplace** : — (complète ADR-0051 et ADR-0052)

## Contexte

Le serveur encode deux sortes de textes avec mDenseOn (`crates/crible-encode/src/model.rs`) :

- les **requêtes**, au moment de la recherche, en fp32 par défaut (ADR-0052) ;
- les **passages sans vecteur**, au moment de l'écriture en ligne (`crates/crible-store/src/online.rs`)
  et du contrôle 9 de la recette (`attach.rs`, INV-11), toujours en fp32.

Chaque texte est encodé seul, par une session ONNX Runtime protégée par un verrou. Sur le
processeur, c'est raisonnable : un passage occupe déjà les cœurs. Sur un GPU, un texte seul laisse
presque toute la puce inoccupée ; le débit vient du traitement par paquets.

L'image CUDA (ADR-0162) choisit le périphérique par `[encoder].device`. Le propriétaire demande de
mesurer l'encodage GPU contre l'image processeur 1.1.0, en fp32, et en int8 ou fp16 si possible.

## Décision

1. **Périphérique** : avec `[encoder].device = "cuda"`, toutes les sessions de l'encodeur
   (requêtes et passages) sont créées avec le fournisseur `CUDAExecutionProvider` du plugin
   (ADR-0162), sur le premier périphérique CUDA. Le processeur reste le fournisseur de secours
   d'ONNX Runtime **pour les opérateurs** que le plugin n'implémente pas ; c'est le fonctionnement
   normal d'ONNX Runtime, pas un repli de l'instance.
2. **Encodage par paquets des passages** : l'encodeur reçoit une méthode qui encode une liste de
   textes d'un même côté en un seul appel, avec un remplissage à droite jusqu'au plus long texte
   du paquet et le masque d'attention correspondant. Le regroupement CLS lit la ligne 0 de chaque
   texte, que le remplissage à droite ne déplace pas.
   - L'écriture en ligne encode ses passages par paquets de **32** au plus, triés par longueur en
     jetons pour limiter le remplissage, puis rend les vecteurs dans l'ordre d'origine.
   - Cette taille est une constante, pas une clé de configuration : la mesure MES-19 dira si elle
     doit changer.
   - Le même chemin sert sur le processeur : il n'y a qu'une façon d'encoder une liste. Sur le
     processeur, la mesure MES-19 compare aussi ce chemin à l'encodage texte par texte de la 1.1.0.
3. **Les requêtes restent encodées une par une** : une recherche n'a qu'une requête.
4. **Précision du produit inchangée** : le fp32 reste la seule précision des passages, et le
   défaut des requêtes (ADR-0052). La recette garde son seuil de 0,999 (Q-06, ADR-0052), qui
   s'applique aussi à un encodage sur GPU.
5. **fp16 et int8 sont mesurés, pas livrés** :
   - le **fp16** sur GPU est mesuré dans MES-19 avec un graphe converti (entrées et sorties en
     fp32), avec sa fidélité au fp32 au seuil de MES-04 ;
   - l'**int8** dynamique d'ADR-0052 n'a pas de noyaux CUDA pour ses opérateurs quantifiés sur la
     capacité de calcul 12.1 ; il est mesuré sur le processeur seulement, et le rapport le dit.
   Une précision de plus dans le produit demandera son ADR, appuyé sur MES-19.

## Conséquences

- **Positives** :
  - Le débit d'encodage sur GPU peut être mesuré tel que le serveur le sert.
  - Un seul chemin d'encodage des listes, testé sur le processeur par l'intégration continue.
- **Négatives / coûts** :
  - Un passage encodé dans un paquet peut différer d'un passage encodé seul de quelques ulp, à
    cause du remplissage. Le contrôle 9 et INV-11 tolèrent cet écart (seuil 0,999).
- **À surveiller** : la mémoire GPU d'un paquet de 32 passages longs (jusqu'à 8 192 jetons pour
  mDenseOn) sur un GPU partagé ; MES-19 la relève.

## Alternatives écartées

| Alternative | Pourquoi écartée |
|---|---|
| Garder l'encodage texte par texte sur GPU | Mesuré dans MES-19 comme point de comparaison, mais il laisse le GPU presque vide |
| Clé `[encoder].batch_size` | Pas de configuration pour une valeur fixe (règle d'or 12) tant qu'aucune mesure ne demande de la régler |
| Livrer le fp16 sur GPU en 1.2.0 | Pas de mesure de fidélité encore ; une précision du produit passe par un ADR |

## Références

- ADR-0051, ADR-0052, ADR-0053, ADR-0162 ; INV-11 ; MES-04, MES-05 ; MES-19.
