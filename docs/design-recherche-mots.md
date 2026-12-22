# La recherche par mots tolère ce qu'on tape — conception et règle

Écrit le 2026-12-22, **avant le moteur**. La règle du § 2 et le jeu de requêtes sont gelés : une
modification fait un jeu neuf, daté, et annule les relevés de celui-ci.

## 1. Le problème

« facture » ne trouve pas « factures », « eloise » ne trouve pas « éloïse », et « le », « de »,
« que » comptent comme des mots cherchés. Les champs de l'index passent par l'analyseur `default` de
tantivy : découpage, minuscules, rien d'autre.

## 2. Le banc et la règle, gelés

`cargo xtask measure-tolerance`, corpus inventé de 3 000 messages français et anglais (graine
20261222), 120 requêtes (`xtask/src/tolerance_queries.rs`), chacune avec sa cible et un piège :

- **64 exactes**, qui emploient les mots mêmes de la cible : mot, nom propre, référence, adresse,
  phrase entre guillemets, anglais, faux amis (« wedding », « marche » et « marché »), et quatre
  pièges qui répètent la variante jusque dans le sujet ;
- **56 tolérantes** : accents oubliés, pluriel, féminin, conjugaison, phrase ordinaire.

« Avant » et « après » sont deux index du même corpus, écrits par le même chemin. La règle, toutes
clauses exigées :

1. **aucune requête exacte ne perd un rang** ;
2. **un message qui porte tous les mots tapés, tels quels, passe devant tout message à qui il en
   manque un** — pour un mot seul : le mot exact devant ses variantes. Vérifié sur le texte des
   messages, pas par l'index ;
3. un piège ne passe **jamais** devant la cible d'une requête exacte, et devant celle d'au plus
   **3** requêtes tolérantes ;
4. des 56 tolérantes, au moins **50** ont leur cible dans les dix premiers, **20 de plus** qu'avant au
   moins, et aucune n'en sort.

Le banc établit des mécanismes et l'absence de recul. Il ne dit pas quelle part des recherches
réelles y gagne, et il ne juge ni le critère 1 ni le critère 8 de la phase 4.
