# Retrouver un ancien message avec ce dont on se souvient — conception et règle

Écrit le 2026-12-29, **avant le moteur** (l'ordre exact est au § 3). Le jeu de
requêtes, la réserve et la règle du § 3 sont gelés : une modification fait un jeu neuf, daté, et annule
les relevés de celui-ci.

« Facture de Paul l'an dernier », « mail de la banque en mars », « le pdf du plombier », « ce que
j'ai envoyé à Martine cet été », « billet de train 2024 » : une personne, une époque, une pièce, un
sens, et quelques mots.

## 1. Ce que perd un vieux message aujourd'hui

Lu dans le code au commit `ce6d429`.

| | Aujourd'hui | Ce que ça coûte à un vieux message |
|---|---|---|
| Nombre de résultats | la coquille en demande 200, `mail search` 20, un outil MCP 20 ; le démon n'en rend jamais plus de 500 | au-delà, il n'existe pas |
| Page suivante | aucune ; `truncated` dit seulement que la liste a pu être coupée | rien ne permet d'y aller, sinon changer de mots |
| Total | aucun ; l'écran compte les lignes reçues | « 200 résultats » se lit comme un total |
| Ordre | la pertinence seule, sans prime au récent ; le tri par date existe dans l'API, ni l'écran ni `mail search` ne le demandent | il n'est pas désavantagé, mais **rien ne le distingue** : dix factures de Paul ont presque la même note, et l'ordre entre elles est celui du hasard |
| Époque | « mars », « 2024 », « l'an dernier » sont cherchés **comme des mots** ; la date est indexée et personne ne s'en sert | « l'an dernier » remonte ceux qui *écrivent* « dernier » |
| Personne | l'expéditeur et les destinataires sont cherchés comme du texte, le nom valant deux fois un mot du corps ; le carnet ne sert pas | « de Paul » remonte aussi ceux qui parlent de Paul ; un message adressé à `mpetit@…` sans nom n'est pas trouvé par « Martine » |
| Pièce jointe | « pdf » est un mot ; le texte des PDF est cherché, **ni le nom des fichiers ni leur type** | « le pdf du plombier » remonte ceux qui écrivent « pdf » |
| Dossiers | tous, corbeille et indésirables compris, envoyés compris ; `folder:` répond avec les dossiers d'aujourd'hui | rien n'est exclu, et la ligne ne dit pas d'où elle vient |
| Index en cours | la recherche attend l'ouverture de l'index ; un message pas encore indexé manque, sans que la réponse le dise ; l'ancien index répond pendant que le neuf se construit | les accents et les pluriels manquent pendant ce temps, et `server.hello` le dit |
| Le sens | 50 à 200 voisins, sans regarder la date ni la personne | il ramène des messages de la mauvaise année |

Tous les mots à la fois d'abord, puis une partie : c'est déjà bon, et c'est gardé.

## 2. La conception

### 2.1 Une interprétation ajoute, elle n'enlève pas

La demande tapée est découpée en **morceaux** : ceux qu'on a compris (« de Paul », « l'an dernier »)
et les mots. Chaque morceau compris a **deux lectures** : ce qu'il veut dire, et les mots tels quels.
La liste se compose de trois groupes, chacun sans ce que le précédent a déjà rendu :

1. **tout y est, comme compris** — chaque morceau dans son sens, chaque mot sous n'importe quelle
   forme — et **tout y est, à la lettre** — la réponse d'aujourd'hui, tant qu'elle porte tous les
   mots. Les deux listes sont **alternées**, une ligne sur deux. Derrière elles, ce qui mélange les
   deux lectures (« commande mars l'an dernier » : la marque, dans la bonne année) ;
2. **une partie y est**, le plus de morceaux satisfaits d'abord. Une date juste à côté compte un
   peu : la mémoire des dates est mauvaise ;
3. le reste de ce que les mots seuls trouvent.

**Pourquoi alterner et pas additionner des rangs** : à `K = 60`, une cible cinquième de la liste
comprise, mal placée ailleurs, finirait vers la dixième place. En alternant, la place d'un message
est **au plus le double** de celle qu'il avait dans l'une des deux listes, quoi qu'on ait mal compris
de l'autre. C'est une propriété, pas un réglage.

**Qui commence ?** La lecture comprise si elle est *claire* — « en mars », « de Paul » avec Paul au
carnet, « l'an dernier » —, la lettre si elle est *douteuse* : « mars » seul, « été » seul, une année
nue, un prénom nu. Le premier d'hier reste alors premier.

**Rien ne filtre**, sauf ce que l'utilisateur a choisi à la main (§ 2.5). « En mars » compris de
travers ne cache donc aucun message : il change l'ordre.

Guillemets, champ, opérateur : rien n'est interprété, la réponse est celle d'aujourd'hui à
l'identique (`index::uses_operators`, la même règle partout). La recherche d'avant ne change pas
d'une ligne : `Searcher::search`, `Mailbox::search` et l'outil MCP rendent ce qu'ils rendaient.

### 2.2 Ce qui est compris

**La période.** Le jour d'aujourd'hui et le fuseau sont **donnés** au moteur ; `mailcore` ne lit
aucune horloge. Une période est un intervalle de jours, fin exclue.

| On tape | On comprend (aujourd'hui : 29 décembre 2026) |
|---|---|
| « 2024 », « en 2024 » | l'année. Seule, elle est douteuse ; dans `2024-118`, ce n'en est pas une |
| « en mars », « mars 2024 », « mars dernier », « le 3 mai 2021 », `2021-05-03`, `03/05/2021` | sans année, le mois de mars le plus récent déjà commencé ; « dernier », le plus récent fini |
| « début », « mi- », « fin » | la quinzaine d'un mois, quatre mois d'une année |
| « l'an dernier », « l'année passée », « cette année » | 2025 ; 2026 |
| « cet été », « l'été dernier », « été 2023 », « au printemps » | printemps du 1ᵉʳ mars au 21 juin, été du 1ᵉʳ juin au 22 septembre, automne du 1ᵉʳ septembre au 21 décembre, hiver du 1ᵉʳ décembre au 20 mars : les deux définitions courantes réunies. « Hiver 2023 » prend les deux hivers qui touchent 2023 |
| « Noël 2023 » | du 1ᵉʳ décembre au 6 janvier |
| « la semaine dernière », « le mois dernier », « hier », « avant-hier », « ce mois-ci » | du lundi au dimanche ; le mois civil |
| « il y a deux ans », « il y a trois mois », « il y a quinze jours » | l'année civile, et six mois autour de la date ; le mois, et quinze jours ; la semaine autour |
| « depuis », « après », « avant », « entre … et … », « de … à … » | « après 2023 » commence le 1ᵉʳ janvier 2024 |

**Une voie n'est ni quelqu'un ni une date** : derrière « rue », « avenue », « boulevard », « allée », « quai »,
« impasse », « faubourg », le nom reste des mots — « avenue du 8 mai 1945 ». « Place » n'y est pas, c'est
aussi un billet.

Ne sont pas des périodes : « mais » ; « a été », « ont été » ; « mai » ou « avril » dans le nom d'une
personne connue ; « may » sans « in » ni année ; « la dernière année ».

**La personne.** Un nom n'est reconnu que s'il est **au carnet** — nom affiché, ou partie d'adresse.
« De », « par », « chez », « reçu de » disent l'expéditeur ; « à », « envoyé à » le destinataire ; un
nom nu, ou « avec », les deux. « De » n'annonce personne quand le mot qui suit n'est pas au carnet :
« billet de train » reste trois mots. Un nom nu n'est retenu que si deux mots désignent ensemble la
même personne, ou si l'utilisateur lui a déjà écrit : les noms d'expéditeurs automatiques sont faits
de mots ordinaires.

**Deux homonymes ne se départagent pas en silence.** « Paul » désigne *tous* les Paul du carnet, la
réponse dit lesquels, et c'est à l'utilisateur d'en choisir un. On cherche le nom **et** les adresses
qui le portent : un message adressé à `mpetit@…` sans nom affiché est alors trouvé par « Martine ».

**La pièce jointe.** « Pièce jointe », « pj », « fichier joint » : le message en déclare une. « Pdf » :
il porte un PDF, que le démon a déjà recensé. « Photo », « image », « excel », « word » : **le type
n'est pas rangé**. On ne garantit que « il y a une pièce », et la réponse le dit
(`exact: false`). Ces mots restent aussi cherchés comme des mots.

**Le sens.** « Que j'ai envoyé », « mes messages à » : l'expéditeur est une adresse d'un de mes
comptes, ou le message est dans un dossier d'envoyés. « M'a envoyé », « reçu de » : l'inverse.

**Le dossier.** « Dans le dossier Travaux », « dans la corbeille » : les dossiers d'aujourd'hui.

Les mots « mail », « message », « courriel » ne sont exigés que si la demande n'a rien d'autre.

### 2.3 Pas de changement d'index

Tout ce qui précède se lit dans ce qui existe : `date`, `from` et `to` dans l'index ; le carnet, les
pièces, les PDF et les dossiers dans SQLite, dont les numéros de message deviennent une condition.
**Ni schéma SQLite, ni index à refaire, ni retour en arrière à prévoir.**

Ce que ça laisse de côté : **le nom des fichiers joints ne se cherche pas**, et le type d'une pièce
qui n'est pas un PDF n'est pas vérifié. Il y faudrait un champ de plus, donc un troisième répertoire
à côté de `search/` et `search-2/`, à refaire une fois depuis les blobs et à tenir à jour en triple
tant que les anciens existent. À joindre au prochain changement d'index, pas à faire pour ça seul.

**Ce que ça coûte**, en opérations : une demande qui peut nommer quelqu'un lit tout le carnet une fois ;
« une pièce », « envoyé », un dossier ou « sans la corbeille » lisent chacun la liste des numéros de
message concernés, puis l'index la parcourt — une part de la boîte, pas quelques lignes. Une demande
comprise fait jusqu'à sept passages dans l'index au lieu d'un à trois. Le temps est mesuré au § 5.

Aucune dépendance nouvelle dans `mailcore`. Le fuseau est lu avec `jiff`, déjà au graphe et déjà
employé par la coquille : le décalage d'un jour dépend des règles d'été de son année.

### 2.4 Rien sous le verrou de la boîte

La recherche tenait la boîte tout du long. Celle-ci ne la prend que pour copier une poignée sur
l'index et lire le chemin du store ; le carnet, les dossiers et les lignes se lisent par **une
connexion SQLite à elle, en lecture seule**.

Bornes : mille caractères, trois personnes, une période, quatre morceaux d'autre sorte, vingt
adresses par personne, cinq mille résultats par recherche. Au-delà, la réponse le dit.

### 2.5 L'API

`search.query`, les champs d'aujourd'hui inchangés, et de plus :

| Demande | |
|---|---|
| `interpret: true` | comprendre la demande. **Absent, la réponse est celle d'avant** : un client ancien ne sait ni montrer ni retirer ce qui a été compris |
| `as_words: ["period", …]` | ne pas comprendre ces genres-là : `person`, `period`, `attachment`, `direction`, `folder` |
| `filters` | ce que l'utilisateur a choisi **à la main**, et qui filtre : `person` (`{"message": 4812}` ou `{"address": "…"}`, et `role` : `from`, `to`, `with`), `since`, `until` (jours civils, fin exclue), `attachment`, `folder`, `bin: false` pour écarter corbeille et indésirables, compris par défaut. Un genre filtré n'est plus cherché dans le texte |
| `zone`, ou `utc_offset` | le fuseau du client, qui n'est pas celui du démon |
| `sort: "date"` | les messages où tout y est, d'une lecture ou de l'autre, du plus récent au plus ancien ; sans date, à la fin |
| `after` | le curseur de la page précédente |
| `places: true` | seul, sans comprendre ni filtrer : la réponse d'avant, dans son ordre, plus `rows[].places`. Pour un écran qui veut le dossier sans rien changer d'autre |

| Réponse | |
|---|---|
| `interpretation.applied` | **ce qui a vraiment été appliqué** : `kind`, `source` (`query` ou `filter`), `text` et `span` (octets du texte tapé), `clear`, et selon le genre `since`/`until`, `role`/`name`/`people`, `piece`/`exact`, `sent`, `folders` |
| `interpretation.words` | les mots restés des mots |
| `total`, `total_exact` | le nombre de messages de la liste, ou « au moins » |
| `complete` | combien, en tête, satisfont tout : c'est là que l'écran coupe |
| `next` | le curseur de la suite, absent à la fin |
| `rows[].match` | `all`, `some` ou `meaning` |
| `rows[].places` | les dossiers du message, avec leur compte et l'état lu, le plus parlant d'abord |
| `by_meaning` | sur la première page, les messages trouvés par le sens seul |

`server.hello` annonce `search_features: ["interpret", "filters", "pages", "places", "excerpts"]`. **Un démon ancien ignore
ce qu'il ne connaît pas** : il rendrait toute la boîte sous l'étiquette « 2023 ». D'où l'annonce, et
l'écho dans chaque réponse. Un démon ancien n'a ni l'un ni l'autre, et le client retombe sur la
recherche d'avant.

**La page suivante est stable** parce que la liste ne se recalcule pas : le démon garde les numéros
des seize dernières listes, et le curseur désigne l'une d'elles. Du courrier peut arriver entre deux
pages. Une liste oubliée — seize autres recherches, un redémarrage — rend une erreur distincte, et le
client redemande la première page.

**Les réponses à l'étude d'écran** (`audit/33`), quand elles s'en écartent :

- *« Dans le doute entre deux Claire, garder le mot et rendre `applied: false` »* : ici les deux
  Claire sont comprises ensemble, et nommées. Personne n'est choisi en silence, et « de Claire »
  écarte quand même ceux qui ne font que parler d'elle ;
- *« Un genre appliqué filtre »* : seul un choix à la main filtre. Compris dans le texte, il classe.
  `complete` est donc le nombre à afficher, et `total` celui de tout ce que la liste contient ;
- *« Le sens ne s'ajoute qu'en bas »* : en bas de cinq mille lignes, personne ne le verrait. Il a son
  propre tableau, `by_meaning`, et ne déplace aucune ligne. Un message peut être dans les deux ;
- **pas faits ici** : les nombres par année ou par personne (B3), ce que donnerait
  le retrait d'un filtre (B4), les noms mal tapés (C). Les
  extraits (B2) ont leur appel, § 2.6.

Entrée ou recherche à chaque lettre : l'API permet les deux, chaque demande étant indépendante. Les
recherches récentes sont l'affaire du client ; le démon n'en écrit aucune.

**Le sens** cherche les mots de la demande, sans la période ni la pièce, et ne rend que des messages
qui satisfont ce qui a été compris et ce qui a été filtré.

**MCP** : la liste des outils est close et `search_mail` répond comme avant. Un modèle y gagnerait ;
c'est une décision à part, parce que l'ordre de ses réponses changerait.

**Le journal** ne reçoit que des nombres : ni la demande, ni un nom, ni une date compris.

`mail search` comprend la demande, dit ce qu'il a compris, et gagne `--as-words`, `--sort` et
`--page`. Un morceau douteux y porte « (peut-être) ». Un démon ancien se reconnaît à l'absence
d'`interpretation`, et la commande le dit.

Le code d'une liste oubliée est `-32010`. Un champ inconnu dans `filters` est refusé. Une limite :
filtrer par destinataire compare l'adresse morceau par morceau, donc `paul@exemple.invalid` garde aussi
`jean.paul@exemple.invalid` ; par expéditeur, la comparaison est exacte.

### 2.6 Les extraits

`search.excerpts {ids, words}` : vingt messages au plus, un de plus est refusé. `words` est
`interpretation.words`, ou la demande entière en un seul morceau quand elle emploie la grammaire. La
réponse est `excerpts`, une ligne par message regardé, dans l'ordre demandé :

| | |
|---|---|
| `text` | un passage de deux cents octets environ, sur une ligne, là où il y a le plus de mots différents. Absent : rien à montrer |
| `marks` | la place des mots dans `text`, en octets UTF-8, fin exclue. Les formes sont celles du moteur : « facture » marque « Factures » ; une phrase entre guillemets, elle seule |
| `before`, `after` | du texte précède, ou suit |
| `in_attachment` | un mot absent du corps est dans un PDF joint |

`pending` porte les messages que le temps imparti — trois dixièmes de seconde — n'a pas laissé regarder : ce
n'est pas « rien trouvé », il faut les redemander. Le premier est toujours regardé, donc redemander avance.

Un message absent, illisible, trop lourd ou qui fait paniquer une bibliothèque rend une ligne vide, et ne
change rien aux autres. Bornes : 4 Mio lus par message, 1 Mio de HTML, 256 Kio de texte, trente-deux mots.
Les extraits ont leur propre connexion SQLite et passent un appel à la fois : ni la boîte ni la recherche
n'attendent derrière. Ce qui en est montré, et ce qui ne l'est jamais : `docs/PRIVACY.md`, § 8 octies.

Deux limites. Un mot trouvé dans le sujet, le nom ou une partie cachée ne se dit pas : la ligne est vide.
Et « dans une pièce jointe » ne connaît que les PDF.

## 3. Le banc et la règle, gelés

`cargo xtask measure-souvenir` : 8 000 messages inventés sur dix ans (graine 20261229), avec des
homonymes, une liste de diffusion, des réponses qui citent (« Le 12 mars 2021, Paul Durand a
écrit : »), des envois, des pièces, des messages sans date. 98 requêtes (`xtask/src/souvenir_queries.rs`) :

- **76 où comprendre doit servir** : période, personne, pièce jointe, sens, plusieurs à la fois,
  anglais. La cible a au moins dix **leurres qui portent les mêmes mots** et dont une seule chose ne
  va pas ; aucun autre message du corpus, ou presque, n'est une bonne réponse, ce qu'un test vérifie
  sur le texte des messages et pas par l'index ;
- **16 pièges**, à lire à la lettre : « commande barres mars », « promis mais pas livré », « le chèque
  a été encaissé », « dossier 2024-118 », « rue Paul Bert », « carte de visite », « la facture de
  mars » reçue en avril. Leurs leurres sont ceux que la mauvaise lecture ferait remonter ;
- **6 exactes**.

La règle, toutes clauses exigées :

1. **rien n'est perdu** : pour chaque requête, tout message que les mots seuls trouvent est encore
   dans la liste, une fois ;
2. une requête exacte rend la même liste, dans le même ordre ;
3. des 76, **90 %** ont leur cible dans les dix premiers et **65 %** la première, **40 points de plus**
   qu'avant dans les dix, et aucune n'en sort ;
4. la cible d'un piège qui était dans les **trois premiers** y reste ;
5. **90 %** des 76 sont comprises exactement comme le jeu le dit : la bonne personne, le bon côté, les
   mêmes jours ;
6. le banc de la recherche tolérante (`docs/design-recherche-mots.md`), rejoué **à travers** cette
   recherche-ci, tient toujours sa règle.

**Une réserve de 40 requêtes** (30, 8 pièges, 2 exactes) est lue **une fois**, quand le moteur est
fini : les clauses 1 et 2, **80 %** dans les dix, un piège au plus. Son relevé est publié, bon ou
mauvais, et rien n'est réglé ensuite.

Contrôles négatifs, qui doivent faire refuser la règle : les dates échangées entre messages, les
personnes échangées, aujourd'hui décalé d'un an.

**Empreintes** du jeu et de son corpus : `212f340396c99a13` ; de la réserve : `ff3fb8fcc4423478`.

**Au gel**, le bras « après » du banc est encore la recherche par les mots : la règle est refusée, 40 des 76
cibles sont dans les dix premiers, 12 sont premières, rien n'est compris.

**L'ordre exact des choses**, puisque c'est lui qui fait la valeur d'un gel. La règle, les seuils et les
requêtes ont été écrits avant le moteur et n'ont jamais été changés pour lui. Mais les tests du banc
n'ont tourné qu'une fois le moteur écrit, et ils sont tombés : des requêtes avaient moins de dix leurres,
quatre avaient trop d'autres bonnes réponses. Une première correction a précédé tout relevé du moteur ;
la seconde — trois fois plus de leurres, et un mot de plus dans « la recette des bugnes de maman »,
« ordonnance renouvelée du cabinet faure » et, dans la réserve, « inventaire des biens » — a suivi un premier relevé où la règle était déjà tenue. Elle
rend le banc plus dur, pas plus doux. La réserve n'a pas été lue avant la fin.

**Ce que ce banc ne dit pas.** Le jeu, les leurres et le moteur ont le même auteur, qui avait lu le
moteur des mots avant d'écrire les requêtes ; la réserve aussi. Il établit des **mécanismes** et
l'absence de recul. Il ne dit ni ce que les gens tapent, ni combien de recherches réelles y gagnent,
et il ne juge aucun critère de la phase 4.

## 4. Relevé du 2026-12-29

| | Avant | Après | Exigé |
|---|---|---|---|
| Cible dans les dix premiers, sur 76 | 40 | **76** | 69 |
| Cible première | 12 | **67** | 50 |
| Comprises exactement | 0 | **76** | 69 |
| Pièges qui prennent, sur 16 | — | **0** | 0 |
| Messages perdus, requêtes exactes changées | — | **0** | 0 |
| Banc tolérant à travers cette recherche, dans les dix | 54 | **54**, règle tenue | règle tenue |

La recherche d'avant rend le même relevé tolérant, ligne à ligne, qu'avant ce travail.

**Contrôles négatifs du banc**, tous refusés : dates échangées, 51 dans les dix et 33 premières ;
personnes échangées, 30 et 27 ; aujourd'hui décalé d'un an, 68 et 53, 54 comprises.

**Ce qui rate encore.** Cinq pièges sur seize sont mal lus, sans que la cible sorte des trois premiers où
elle était : « martin pêcheur » nomme quelqu'un, « place de mai », « été comme
hiver » et « commande barres mars » une époque. La phrase « compris » y est donc fausse, d'où
« peut-être » et le bouton qui rend à la lettre. « La facture de mars », reçue en avril, passe de la
cinquième à la neuvième place : la règle ne protège que les trois premières. « Photos -nadia » rend la
même liste ; son rang affiché change parce que les ex æquo se comptaient au milieu.

**La réserve, lue une fois**, moteur fini, et rien n'a été réglé ensuite : sur 30, 16 cibles dans les dix
premiers avant, **30** après, 27 premières ; 28 comprises ; aucun piège ne prend. Quatre pièges sur huit
sont mal lus (« mars attacks », « billet de 2000 lires », « gardé en photo », « claire comme de l'eau »),
et « gardé en photo » passe de la première à la deuxième place. Deux demandes ont le bon premier résultat
sans la bonne lecture du côté : « travaux chez paul lemoine », « ce que m'a envoyé Paul Avril ».

Un sans-faute sur un jeu et un moteur du même auteur dit que les mécanismes marchent, pas que la
recherche est bonne : il faut maintenant de vraies demandes.

## 5. Le temps, relevé du 2026-12-29

`cargo xtask measure-souvenir-speed` : une boîte inventée de 75 000 messages, trois comptes, 60 dossiers,
neuf mille correspondants, 18 720 messages avec pièce jointe dont 6 364 PDF, dans un store jetable. Chaque
demande passe par `search.query`. Trois tours, le premier jeté.

**Ce que ça vaut.** Un serveur Linux partagé, chargé de 7 à 14 pendant les relevés, pas le PC ; des
messages courts ; aucun modèle du sens. L'écart avant-après, d'un facteur un et demi à
quatre, dépasse la dispersion ; le deuxième chiffre des millisecondes, non. « Un service neuf » veut dire processus neuf,
**pas disque froid** : le cache du système était chaud.

Médianes en millisecondes, tours 2 et 3 ; la dernière colonne est la dispersion après correction.

| Demande | Avant | Après | min – max |
|---|---|---|---|
| mots seuls | 22 / 26 | 7,4 / 10,0 | 6,8 – 16 |
| une personne | 58 / 63 | 28 / 30 | 25 – 40 |
| une période | 23 / 29 | 15 / 13 | 12 – 26 |
| un PDF | 51 / 61 | 13 / 18 | 12 – 23 |
| une pièce jointe | 80 / 90 | 22 / 22 | 20 – 45 |
| envoyé | 80 / 92 | 26 / 25 | 25 – 39 |
| un dossier | 43 / 47 | 16 / 16 | 14 – 23 |
| tout ensemble | 114 / 123 | 46 / 44 | 41 – 68 |
| filtres sans un mot (année et pièce) | 22 | 11 / 9 | 7 – 21 |
| triée par date | 18 / 20 | 11 / 9 | 9 – 18 |
| page suivante | 0,7 / 0,5 | 0,6 / 0,6 | 0,5 – 3,2 |
| première demande d'un service neuf | 56 / 88 | 43 / 38 | — |

La cible, moins de 100 ms à chaud, est tenue partout. La recherche à la lettre, sur les mêmes mots, prend
1 à 4 ms.

**Ce que la mesure accusait.** Ni le carnet (1,7 ms) ni la liste des pièces jointes (11 ms au plus) : les
cinq passages qui notent les messages, 60 ms, et les deux comptes, 33. Deux corrections, donc : les
listes de numéros sont traduites en documents une fois par demande au lieu d'une fois par passage
(`recollect::among`), et les colonnes de l'index s'ouvrent une fois par passage au lieu d'une fois par
message.

**Ce qu'elle a trouvé sans le chercher : tantivy 0.26.1 se trompait de messages.** La même boîte, indexée
trois fois, rendait 4 791, 4 514 puis 4 551 messages à la même demande, et 24 261, 29 493 puis 29 435 à une
autre. C'est son défaut n° 3086, corrigé en 0.26.2 : avec elle, deux boîtes donnent toutes deux 4 792 et
32 647. Le banc gelé, à huit mille messages, rend le même relevé dans les deux versions : il ne pouvait
pas le voir. `recollect::exhaustive` le montre sur une demande de trois messages : 0.26.1 en rend un quatrième. Les colonnes « avant » et « après »
ci-dessus n'ont donc pas tout à fait le même travail : après, il y a plus de messages à noter. Les mêmes
corrections, relevées avec 0.26.1 sur une machine un peu moins chargée, donnaient 33 ms pour tout ensemble.
