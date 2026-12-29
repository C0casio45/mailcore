# Privacy by design

Le mail est le format de document le plus hostile qui soit : du HTML arbitraire écrit
par un inconnu, conçu pour pister. La position de mailcore est **rien ne sort sans un
clic explicite**.

Principe de mise en œuvre : la protection est **appliquée par le moteur de rendu**
(CSP, `sandbox`), jamais par du code applicatif qu'on pourrait oublier d'exécuter sur
un chemin détourné. Le code applicatif (assainissement) est la deuxième ceinture,
pas la première.

**Une exception mesurée, à lire avant de se fier à cette hiérarchie** : pour `<iframe>`,
WebView2 ouvre la connexion TCP *avant* de refuser la requête. Seul l'assainisseur ferme cette
fuite. Voir « Étage 2 » plus bas.

## 1. Aucun chargement distant par défaut

Le message est rendu dans une `<iframe>` avec une CSP stricte :

```
default-src 'none';
img-src 'self' data: blob:;
style-src 'unsafe-inline';
script-src 'none';
frame-src 'none';
connect-src 'none';
font-src 'self';
form-action 'none';
```

Conséquence : images distantes, feuilles de style externes, polices web, pixels
espions, requêtes de fond — tout est bloqué au niveau du moteur. Pas « pas affiché » :
**pas requêté**. Aucun paquet ne quitte la machine.

`sandbox="allow-popups allow-popups-to-escape-sandbox"` et rien d'autre.
Pas de `allow-scripts`, pas de `allow-same-origin`, pas de `allow-forms`.

## 2. Le déblocage est explicite, par message

**La coquille native n'offre pas ce déblocage.** Son bandeau dit ce qui a été bloqué et n'a pas de
bouton : son rendu ne sait charger aucune image distante, et celui qui existait annonçait des requêtes
qui ne partaient pas. Les règles ci-dessous sont celles de l'API et de la coquille Tauri, qui le
proposent : « Contenu distant bloqué — 3 traceurs détectés. [Afficher les images] ».

- Le déblocage vaut **pour ce message uniquement**, pas pour l'expéditeur, pas pour
  la session, jamais globalement.
- Une préférence par expéditeur est possible plus tard, mais toujours en opt-in
  explicite, jamais proposée dans le bandeau du premier message.
- L'état débloqué n'est pas persisté par défaut.

## 3. Détection et comptage des traceurs

À l'**ouverture** d'un message, on relève les ressources distantes de son corps HTML :

- images de 1×1 ou de dimensions déclarées nulles ;
- URL portant un identifiant unique corrélé au destinataire ;
- domaines de traceurs connus (liste embarquée, mise à jour hors ligne).

Le compte est affiché. On ne se contente pas de bloquer silencieusement : montrer
qui tente de pister est une fonctionnalité.

**Les hôtes sont conservés, les URL complètes non.** Une URL de traceur *est* l'identifiant
corrélé au destinataire : la recopier dans un rapport qui finira dans un journal ou dans une
interface reviendrait à conserver exactement ce qu'on dénonce. L'hôte suffit à dire qui piste.

**Ce relevé n'est pas une barrière**, et c'est ce qui l'autorise à être approximatif. Un faux
négatif y est un compteur trop bas, pas une fuite : la ressource reste bloquée par la CSP et
par l'assainisseur, comptée ou non. Le jour où quelque chose dépendrait de sa sortie pour
décider de charger, il faudrait le réécrire sur l'analyseur HTML.

Mesuré sur le corpus réel, 2026-08-30 : **5 193 images distantes retirées et 1 034 signaux de
traçage sur 500 messages**. Plus de dix images distantes par message, un signal de traçage
tous les deux messages. Ce n'est pas un cas limite qu'on prévient par principe.

## 4. Accusés de réception

`Disposition-Notification-To` et `Return-Receipt-To` ne déclenchent **jamais** d'envoi,
et ne déclenchent **jamais** de fenêtre de confirmation. Une fenêtre est déjà une
fuite d'attention, et un clic mal placé une fuite tout court.

Rien ne signale la demande aujourd'hui, et rien ne permet d'y répondre : ces en-têtes sont ignorés.
Le badge discret et l'action de menu que ce document annonçait n'ont pas été écrits.

## 5. Assainissement avant rendu

Le HTML brut n'atteint jamais le webview. Il passe par `ammonia`, en **liste blanche** :

- `<script>`, `<object>`, `<embed>`, `<iframe>`, `<form>`, `<meta>`, `<link>` supprimés ;
- attributs `on*` supprimés ;
- `javascript:`, `data:` (hors images), `vbscript:` dans les URL supprimés ;
- CSS `position: fixed`, `@import` et `url()` distant neutralisés.

La CSP rendrait déjà tout ça inerte. On le fait quand même : deux barrières
indépendantes, parce qu'une CSP mal formée ne doit pas être un point de défaillance unique.

### Ce que la mise en œuvre a précisé — 2026-08-30

**Les URL du CSS sont écartées par le nom de la propriété, puis par la valeur.** La liste
blanche des propriétés autorisées dans un attribut `style` ne contient aucune propriété
porteuse d'`url()` — ni `background`, ni `background-image`, ni `content`, ni `cursor`, ni
`filter`. Ce texte en concluait qu'il n'y avait aucune valeur à inspecter ; c'était faux, voir plus
bas la correction du 2026-12-22. `position`, `top`, `left`, `z-index` et
`transform` sont exclues aussi : superposer du contenu permet de faire lire autre chose que
ce qui est affiché. Pour la même raison, une déclaration `margin` à valeur négative est retirée ; un
`text-indent` négatif reste, parce que toutes les puces de Word en sont et qu'il ne déplace qu'une
ligne.

Une exception de lecture, pas de permission, depuis le 2026-12-22 : un `background` dont la valeur
**entière** est une couleur (`#rrggbb`, `rgb()`, un nom d'une liste close) est réécrit en
`background-color` avant ce filtre (`mailhtml::background`). La couleur est recomposée depuis ce qui a
été compris, jamais recopiée, et un attribut au découpage discutable — échappement, commentaire,
chaîne mal fermée — n'est pas touché. `background` reste hors de la liste blanche, qui passe après.

**Les blocs `<style>` partent entièrement**, contenu compris. `ammonia` n'assainit pas une
feuille de style : autoriser la balise laisserait passer `@import url(…)` intact, et écrire
un demi-analyseur CSS produirait exactement la barrière approximative contre laquelle ce
document met en garde. Le coût sur les mails très mis en page est assumé, et le
moteur qui rend les messages mis en page (plus bas) ne reçoit pas non plus ces feuilles.

**Le déblocage est un nouveau rendu, pas une retouche.** §2 demande « Afficher les images »
pour ce message seulement, §5 demande qu'aucune URL distante ne sorte : les deux ne tiennent
ensemble que si l'assainisseur prend une politique et qu'on le rappelle. Rien n'est
persisté, parce qu'il n'y a rien à persister — et le nombre d'images bloquées est un
sous-produit du rendu, donc il ne peut pas mentir sur ce qui a été retiré.

**Le nom de la propriété ne suffit pas — 2026-12-22.** `border: url(…)` porte un nom permis, et
ressortait intact ; un moteur conforme jette la déclaration, mais la garantie dépendait alors de lui.
Toute déclaration dont la valeur contient une fonction qui désigne une ressource (`url(`, `src(`,
`image-set(`…) ou un échappement CSS part entière.

**Un document démesuré est rendu en texte — 2026-12-22.** L'analyse HTML a des règles quadratiques :
un demi-mégaoctet de `<div>` figeait toutes les lectures plus de vingt secondes, parce que
l'assainissement avait lieu sous le verrou de la boîte. Il en est sorti, et le coût se mesure avant,
avec l'analyseur d'`ammonia` lui-même et sans construire l'arbre (`mailhtml::bounds`) : 8 Mio,
512 niveaux, 100 000 éléments, 500 000 morceaux de texte, 16 Mio recopiés, un plafond de comparaisons,
et cinq secondes pour le compte lui-même. Au-delà, le message s'affiche en texte et le dit.

**Un message trop coûteux à analyser se lit en partie — 2026-12-23.** L'analyse MIME sert à tout :
moisson, index, ouverture. `mailcore::mime` parcourt le message avant elle et désamorce, dans une copie,
les endroits connus où elle relirait ou recopierait sans fin. Rien n'est refusé :

- un champ d'en-tête de plus d'un mébioctet, ou dont le décodage coûterait trop, est **coupé** : la suite
  n'est pas affichée ;
- un message joint **encodé** reste un fichier, qu'on peut enregistrer, s'il en contient lui-même plus de
  64, si l'ouvrir en recopierait plus de 64 Mio, ou s'il faudrait y couper quelque chose. Les messages
  joints en clair restent des fichiers au-delà de 64 les uns dans les autres ;
- une frontière de plus de 256 caractères n'est pas cherchée : ce qu'elle sépare se lit d'un bloc ;
- si la lecture entière reste trop chère, tous les messages joints restent des fichiers ; si c'est encore
  trop, seules les pièces du premier niveau s'ouvrent, avec leur nom et leurs octets, et un `multipart`
  rangé dans un autre se lit d'un bloc ;
- le contenu entier n'est un seul texte que si ce premier niveau est lui-même hors de portée : plus de
  300 000 pièces, 35 000 si elles sont encodées, une frontière faite de tirets devant des mégaoctets de
  tirets, ou un type qu'on ne sait pas changer.

Un texte rempli de filets de tirets, ou une archive de centaines de lettres, n'est pas un message coûteux :
il se lit comme `mail-parser` seul le lirait. Quand une lecture est partielle, le journal donne le numéro
interne du message, sa taille et ce qui s'est ouvert, et rien d'autre. Annuler un envoi le relit par le
même chemin ; s'il se lit en partie, le brouillon revient et dit ce qui lui manque. Le relire avec une version corrigée
demandera une colonne : `docs/design-lecture-partielle.md`.

**L'analyseur ne reçoit jamais des octets que le parcours n'a pas acceptés tels quels.** Une coupure n'est
donc jamais défaite, même là où elle n'était pas nécessaire. Limite connue : une pièce qui contient une
frontière déjà employée dans le message, puis un champ coupé — plus d'un mébioctet —, est rendue avec
**trois octets faux**, à l'écran comme dans le fichier enregistré. Un texte encodé qui cite un type refermé
le montre changé. C'est très rare, et la source est intacte.

La source du message reste entière. Ce que cela ne promet pas : les bornes visent les coûts trouvés dans
`mail-parser` 0.11.8, un par un. Elles ne sont ni une limite de temps ni une limite de mémoire, et un
coût qu'on n'aurait pas vu ne serait pas borné. L'analyse a lieu dans le processus qui sert le courrier,
pas dans un enfant borné comme celle des PDF (§8 bis).

### La coquille native change la nature de la garantie — 2026-09-02

Tout ce qui précède décrit un moteur de rendu **configuré pour ne pas aller chercher une
ressource** : CSP `default-src 'none'`, `sandbox` sans `allow-same-origin`, origine opaque.
C'est solide, et c'est appliqué par le moteur plutôt que par notre code — c'était l'argument
décisif du choix de Tauri.

La coquille native (`crates/mail-shell`) n'a pas de moteur. Le corps d'un message y passe par
`mailhtml::sanitize`, comme avant, puis par `mailhtml::blocks` qui le découpe en paragraphes,
citations, puces et liens. Ce que l'interface dessine ensuite est du **texte et des
rectangles**.

**La garantie devient constructive au lieu d'être configurée.** Il n'y a pas de politique de
moteur à tenir : le chemin de rendu d'un message ne contient **aucun code capable d'émettre une
requête**. Pas de chargeur d'images, pas de résolution de police distante, pas de moteur qui
décide seul d'aller chercher une ressource. Une image d'un message n'est pas « bloquée », elle
est **annoncée** :

- `[image distante, non chargée]` quand la source a survécu à l'assainissement — donc quand
  l'utilisateur a demandé « Afficher les images » ;
- `[image bloquée]` quand le sanitizer l'a retirée ;
- `[image embarquée]` pour un `data:` ou un `cid:`, qui ne sortent pas de la machine.

Trois conséquences **au 2026-09-02**, dont deux étaient des reculs. La première et la troisième ne valent
plus que pour l'affichage en texte seul : le rendu mis en page, plus bas, montre les images embarquées et la
mise en forme.

1. **Les images embarquées n'étaient pas affichées non plus.** Décoder un `data:` demande un
   décodeur d'images sur une entrée hostile — un `image` de plus dans l'arbre de dépendances, et
   une surface d'attaque nouvelle sur des octets écrits par un inconnu. Il fallait des tests sur
   des fichiers malformés.
2. **Les liens n'étaient pas cliquables** dans le volet de lecture : un clic ouvrirait une URL
   écrite par l'expéditeur, ce qui est exactement la classe d'action qui doit rester explicite.
   Depuis le 2026-12-22 ils le sont, et un clic demande avant d'ouvrir (§6).
3. **La fidélité baissait sur le mail très mis en page.** Une newsletter à tables imbriquées se
   lit en « mode lecture » : les tables deviennent des lignes, le CSS disparaît. Pour la
   correspondance et les listes de diffusion, c'est fidèle.

**Une précision que la relecture du 2026-09-03 a imposée.** « Aucun client HTTP dans la
coquille » était faux : elle en contient un, `mailapi::client`, pour parler à un démon distant.
La garantie exacte est plus étroite, et il faut l'énoncer telle quelle parce que c'est elle
qu'on tient : **aucun chemin de données ne va du corps d'un message vers ce client**. Ce que la
coquille envoie au démon, ce sont des identifiants de message, un curseur de pagination et la
requête de recherche que l'utilisateur a tapée — jamais un octet venu d'un message. C'est une
propriété tenue par relecture, pas une impossibilité de construction : elle est donc écrite ici
pour être relue, et non affirmée comme un fait de structure.

*Précision du 2026-12-22.* Les images embarquées ajoutent une influence, pas un octet : les `cid:`
d'un corps choisissent **quels rangs** de ses propres pièces sont demandés, à l'ouverture. Seuls
partent l'identifiant du message et ces rangs, vers le démon de l'utilisateur ; l'identifiant écrit
par l'expéditeur reste dans la coquille.

**Retiré depuis — voir `docs/PHASE-2.md`, « Ouvrir dans le navigateur ».** Les deux paragraphes qui
suivent décrivent une échappatoire qui n'existe plus ; le rendu fidèle est maintenant celui de
l'enfant, plus bas.

D'où l'échappatoire, et elle était bornée : **« Ouvrir dans le navigateur »** écrivait le HTML
**déjà assaini** dans un fichier temporaire, avec `mailhtml::MESSAGE_CSP` en `<meta>` dans son
en-tête — un fichier local n'a pas d'en-tête HTTP pour la porter — puis le confie au navigateur
du système. Ce qui s'ouvre là est soumis à la même politique que ce que le service sert à la
coquille Tauri, et ne peut donc pas aller chercher une ressource de plus. C'est une action
explicite de l'utilisateur, sur un message qu'il a choisi.

Ce que ça déplace, dit franchement : le navigateur du système est un logiciel qu'on ne contrôle
pas, et la CSP y est notre seule barrière — il n'y a plus le `sandbox` ni l'origine opaque de
l'`<iframe>`. En échange, le chemin par défaut du volet de lecture n'a plus de moteur du tout.

### Un moteur revient, dans un enfant — 2026-12-22

La coquille native sait maintenant rendre un message fidèlement (`crates/mailview`, moteur Blitz)
et montrer une image jointe. Le point 1 ci-dessus demandait des décodeurs « avec des tests sur des
fichiers malformés » : ils y sont, et ils ne tournent ni dans la coquille ni dans le démon.

**La garantie redevient en partie configurée, et il faut le dire** : il y a de nouveau un moteur,
qui *demande* des ressources. Ce qui la tient, dans l'ordre :

- le HTML passe par `mailhtml::clean` **dans l'enfant, sans drapeau pour s'en passer** — y compris
  quand l'appelant l'a déjà assaini. Plus rien ne retouche ensuite sa sortie comme du texte ;
- le moteur ne sait pas ouvrir de connexion. Il demande à un fournisseur écrit ici, qui sert deux
  choses — une image `data:` matricielle, une partie `cid:` que l'appelant a donnée — et refuse le
  reste. Un test lui donne le message piégé **sans** l'assainir et compte les refus : le zéro
  d'à côté compte donc quelque chose ;
- `blitz-net`, le seul crate de ce moteur qui sache parler HTTP, n'est pas dans l'arbre.

**L'enfant n'a rien à voler.** Son environnement est une liste blanche — pas le jeton du démon —,
il n'ouvre ni SQLite ni fichier hors des polices du système. Sa mémoire est bornée par le système
avant qu'il ne lise un octet, son temps processeur par le parent. **Ce qui n'est pas tenu** : ce
n'est pas un bac à sable. Du code arbitraire dans l'enfant aurait les droits de l'utilisateur ; ce
qui l'empêche d'y arriver est que moteur et décodeurs sont en Rust.

Exactement : cet enfant ne peut pas lancer de processus, il ne survit pas à l'application, et il ne
peut pas dépasser sa mémoire ; il **peut** lire et écrire tous les fichiers de l'utilisateur et ouvrir
des connexions, parce qu'il en garde les droits et que rien dans le système ne les lui retire. Sous
Linux, deux réserves de plus : le superutilisateur est exempté de l'interdiction de lancer, et
l'enfant peut se **remplacer** par un autre programme, sans en ajouter un.

**Ce qu'il répond n'est pas cru.** Il vient de lire un message hostile : longueurs plafonnées avant
d'être réservées, taille d'image calculée et non lue, cibles de liens revérifiées. Sa sortie
d'erreur n'est pas recopiée au journal, qui ne reçoit qu'un code de motif.

Une image distante reste un emplacement gris avec son texte de remplacement. Un SVG n'est jamais
rendu **dans un message** : c'est un document, pas une image. **Joint**, il se dessine depuis le
2026-12-22, sur un clic, dans ce même enfant borné : aucun script n'y tourne, et ce qu'il désigne —
fichier local, serveur, autre image — n'est ni lu ni demandé. Il y manque, voilà tout.

## 6. Liens

- Aucune navigation automatique, aucun préchargement, aucune résolution DNS anticipée.
- La cible réelle est visible avant le clic.
- Avertissement quand le texte du lien ressemble à une URL différente de la cible,
  ou quand le domaine est en punycode.
- Ouverture dans le navigateur système, jamais dans le webview du client.

**La coquille native suit les liens depuis le 2026-12-22** (`mail-shell::links`). Un clic n'ouvre
rien : il affiche l'hôte à part, l'adresse entière, et ce qui la rend suspecte — un texte qui nomme un
autre domaine, un domaine en punycode, une adresse IP, un nom d'utilisateur placé devant l'hôte.
« Annuler » a le focus. `http`, `https` et `mailto` seulement, vérifiés à l'affichage **et** à
l'ouverture. Ce qui s'ouvre ensuite dans le navigateur n'est plus tenu par nous.

« Ouvrir » reste inactif une demi-seconde, sans quoi le second clic d'un double-clic y répondait. Une
adresse de plus de 8 Kio est refusée. Un `mailto:` est **refait** avant d'être montré et ouvert :
destinataires, copies, copies cachées, objet et texte, rien d'autre. Une pièce demandée par le lien —
`attach`, un chemin sur cette machine — est retirée et signalée, et une adresse qui contient un
guillemet, une espace ou un caractère de contrôle refuse le lien entier.

## 6 bis. Ce qui part porte ce qu'on peut lire — 2026-09-11

`docs/PHASE-3.md` promet que rien n'est ajouté en secret à un message qu'on envoie : pas de
`X-Mailer`, pas d'identifiant de suivi, pas de pixel. La promesse tenait sur la lecture du code
de `mailsmtp::compose`, ce qui n'est à la portée de personne d'autre que de qui l'écrit.

Elle est maintenant **vérifiable depuis l'application** :

- `outbox.source` rend les octets RFC 5322 **remis au `DATA`** — le blob lui-même, pas une
  recomposition, qui pourrait diverger de ce qui est parti ;
- `messages.source` fait la même chose d'un message reçu ;
- `mail source --outbox <ligne>` et un bouton « Source » dans la file de la coquille les
  montrent ;
- des tests comparent les noms d'en-têtes de ce que nous composons à une **liste close** de onze, et
  ceux de chaque partie à une liste de trois : message simple, copie, réponse, HTML, signature, pièce.
  Un en-tête de plus les fait tomber. Le nom du logiciel n'est nulle part, pas même dans la ligne qui
  sépare les parties, où il était jusqu'au 2026-12-29.

Deux propriétés de la vue elle-même, qui sont des règles et non des détails :

- **elle n'interprète rien.** Du texte, une police à chasse fixe, aucun `mailhtml`, aucune URL
  suivie. La règle 5 du `CLAUDE.md` y est vraie par construction : il n'y a rien qui puisse
  aller chercher une ressource ;
- **elle neutralise les caractères de contrôle**, dans `mailcore::source`, avant qu'ils ne
  sortent. Un en-tête qui porte `ESC[2J` effacerait le terminal qui l'affiche, donc les en-têtes
  qu'on venait vérifier : une vue dont le rôle est de tout montrer est une cible, et l'octet qui
  la vise vient du message. Le `\r` d'une fin de ligne est la seule exception, et un `\r` seul
  est échappé comme les autres.

### Une citation reprend ce que l'écran montre — 2026-12-24

Un message porte souvent deux corps, et rien n'oblige l'expéditeur à y écrire la même chose. Un HTML
porte aussi des éléments que personne ne voit. La réponse et le transfert reprenaient la partie
texte : on pouvait renvoyer à quelqu'un une phrase qu'on n'avait jamais lue.

- **L'écran fait foi.** S'il montre du HTML, le corps en texte — la citation, le transfert,
  `messages.get`, l'outil `get_message` — se tire de ce HTML assaini, par une seule fonction
  (`mailhtml::visible::read`). Un message en texte seul est rendu tel qu'écrit.
- **Dans le doute, un texte est tenu pour visible.** Perdre une phrase lue à l'écran est pire que citer
  un texte caché d'une façon rare. Seules les façons courantes de cacher sont donc retirées — un élément
  non affiché, transparent, minuscule, coupé, ou poussé loin hors de la page —, et seulement quand la
  valeur écrite est comprise.
- **Ce n'est pas une garantie contre toute mise en page**, ni pour une citation ni pour un modèle qui
  lit : un texte caché autrement peut être cité, transféré ou donné à l'assistant sans se voir. Avant de
  transférer un message douteux, relire la citation. Un texte de la couleur de son fond est cité parce
  que le rendu le rend lisible.
- **À l'inverse, un texte dessiné peut encore manquer**, dans un cas rare : une ligne poussée très loin
  qui revient quand même dans la page se voit à l'écran sans être ni citée, ni transférée, ni donnée à
  l'assistant. Relevé le 2026-12-25, non corrigé. Les règles exactes sont dans `mailhtml::visible`.
- **Le texte de remplacement d'une image distante est à la place de l'image**, comme à l'écran quand
  elle n'est pas chargée, deux cents signes au plus. Il reste après un clic qui la charge. Celui d'une
  image du message n'y est pas, même si l'image manque ou est illisible.
- **Le transfert et l'assistant voient les adresses des liens**, entre chevrons après leur texte :
  aucun des deux n'a le HTML, et un lien trompeur s'y lit comme tel. La citation d'une réponse n'en
  porte pas. Transférer un message transmet donc ses liens de suivi, en clair. Les signes invisibles ou
  qui retournent la ligne sont ôtés du texte du lien — sauf le liant d'un émoji composé, ou d'une
  écriture qui s'en sert, comme le persan ou le hindi — et encodés dans l'adresse. Si les adresses rendent
  le corps trop long, elles sont toutes laissées de côté, et une phrase le dit : le texte passe d'abord.
- **Un corps sans texte le dit** entre crochets — que des images, trop lourd, aucun texte — et signale la
  version en texte que l'écran ne montre pas, sans la donner. Une réponse et un transfert reprennent
  cette phrase telle quelle.
- **La recherche ne change pas.** L'index lit toujours les deux corps, parties cachées comprises : elle
  peut donc trouver un message par un mot que l'écran ne montre pas. La vue « texte seul » de la
  coquille montre elle aussi le texte caché.

## 7. Réseau, au niveau du démon

- Aucune télémétrie. Aucun rapport de plantage sortant. Aucune vérification de
  mise à jour automatique.
- **Notre code ne se connecte qu'à deux sortes de serveurs** : ceux de courrier que l'utilisateur a
  configurés et, pour un compte autorisé par le navigateur, celui des autorisations de son fournisseur —
  `oauth2.googleapis.com` ou `login.microsoftonline.com`. Une fenêtre branchée sur un démon distant
  joint ce démon. Rien d'autre, et des tests tiennent ces listes (`xtask/tests/reseau.rs`).
- **Le système, lui, vérifie les certificats auprès de leur autorité.** À l'ouverture d'une connexion
  chiffrée, Windows peut demander à l'autorité qui a émis le certificat s'il est révoqué. C'est une
  connexion vers un hôte que personne n'a configuré. L'autorité apprend qu'une machine s'intéresse à un
  certificat, à cet instant ; ni le compte, ni le message. C'est mesuré, et gardé exprès : sans cette
  question, un certificat volé puis révoqué resterait accepté (`docs/PHASE-2.md`).
- **Autoriser un compte ouvre une page du fournisseur dans le navigateur** (`accounts.google.com` ou
  `login.microsoftonline.com`), sur un geste. L'adresse du compte y est jointe, pour ne pas la
  redemander. Elle passe donc par la ligne de commande du programme qui ouvre le navigateur, qu'un
  autre programme de cette machine peut lire à cet instant. Aucun secret n'y est.
- Les identifiants et jetons OAuth vont dans le trousseau du système
  (Credential Manager sur Windows), jamais dans un fichier du profil.

### Appliqué côté client — 2026-08-30

`mail daemon login` range le jeton d'API dans le trousseau, une entrée par démon. Il le lit
sur **l'entrée standard**, jamais en argument : un argument de ligne de commande est visible
dans la table des processus par les autres utilisateurs de la machine, et reste dans
l'historique du shell. Aucune variable d'environnement côté client.

**Le démon, lui, lit bien `MAILCORE_TOKEN`, et ce n'est pas une contradiction.** `maild` est
démarré par un gestionnaire de services ou un `compose.yaml`, qui ont leurs propres
mécanismes de secrets et ne passent pas par le shell d'un utilisateur. Les deux côtés n'ont
pas la même surface d'exposition, donc pas la même règle.

Le client refuse par ailleurs d'**envoyer** un jeton à une adresse non locale, tant qu'il ne
parle pas TLS : mettre le secret d'une boîte mail en clair sur un réseau serait la faute que
le critère 10 interdit au démon. La vérification porte sur l'adresse résolue et a lieu avant
l'ouverture de la socket. Le contournement prévu est celui que `docs/ARCHITECTURE.md`
recommande déjà : un tunnel chiffré, et le client vise `127.0.0.1`.

### Un secret ne traverse pas l'API, même pour aller se ranger — 2026-09-11

La coquille sait maintenant déclarer un compte (« Paramètres », au bas de la colonne de gauche). Le champ de mot de passe écrit
dans le trousseau du système **depuis le processus de l'interface**, sans méthode d'API.

Une méthode `accounts.add` aurait deux conséquences, et aucune n'est acceptable :

- le secret **traverserait le JSON-RPC** pour aller se ranger ;
- quiconque détient le jeton d'un démon pourrait écrire dans le trousseau de **sa** machine.

En mode `--daemon`, la page refuse donc d'écrire et le dit — la même règle que `mail account …`
avec le même drapeau, pour la même raison. Et elle **lit** le store directement plutôt que
d'élargir `accounts.list`, qui ne rend délibérément ni hôte ni port : un écran local ne justifie
pas de donner l'infrastructure de lecture de quelqu'un à tout client distant.

Deux conséquences de forme, qui valent d'être écrites :

- **un secret déjà rangé n'est pas redemandé.** `mailauth::session::has_secret` dit sa
  *présence* sans le lire — comme `is_stored` — et un compte se redéclare sans retaper quoi que
  ce soit. Ça évite surtout de refaire un consentement OAuth2 complet pour aboutir au jeton déjà
  là, ce qui est du travail imposé **et** une occasion de tout casser ;
- **le formulaire ne peut pas laisser fuir ce qu'il porte.** `AccountForm` a un `Debug` écrit à
  la main qui masque jusqu'à la longueur du secret, parce que `Request` dérive `Debug` et qu'une
  demande refusée peut finir dans un journal. `#[derive(Debug)]` avait déjà affiché le mot de
  passe de `Credential` : c'est le défaut dangereux de ce projet, et il a maintenant trois tests
  de plus contre lui.
- Si une fonction IA appelle une API distante, elle est **désactivée par défaut**,
  et l'écran de configuration dit explicitement quelles données sortent et vers où.
  Les modèles locaux restent la voie par défaut quand ils suffisent.

### Ajouter un compte lit les réglages de Thunderbird — 2026-12-23

« Ajouter un compte… » reprend ce que Thunderbird connaît, pour que seul le mot de passe reste à taper.
Ce clic, et lui seul, fait lire `prefs.js` dans les profils Thunderbird de cet ordinateur, en lecture
seule ; une fenêtre branchée sur un démon distant ne le fait pas.

- **Ce qui en est gardé** : les adresses, les identifiants, les serveurs de réception et d'envoi, leur
  port, leur chiffrement, et si la connexion passe par le navigateur. Le fichier est parcouru en entier,
  et il peut porter un jeton : rien d'autre n'en sort.
- **Aucun mot de passe n'est lu.** Ceux de Thunderbird sont dans `logins.json`, que mailcore n'ouvre
  pas. Notre propre coffre dit seulement s'il en a déjà un pour ce compte.
- **Rien n'est écrit dans le profil** — un test compare ses fichiers, octets et dates, avant et après.
- **Rien ne sort de la machine** par cette lecture : elle remplit un formulaire. Les serveurs ne sont
  joints qu'une fois le compte ajouté.

## 8. Quand le démon et le client sont sur deux machines

C'est un déploiement pris en charge dès la phase 1, et il déplace une frontière : le
mail traverse le réseau entre le démon et ses propres clients. Il faut être exact sur
ce que la garantie couvre alors.

Ce qui ne change pas : **aucun courrier ne sort vers un tiers.** Le démon ne sert que les clients
que l'utilisateur a autorisés, et le contenu d'un message ne déclenche jamais de
requête, où qu'il soit rendu.

Ce que ça ajoute comme obligations :

- **Chiffrement obligatoire hors interface locale.** Un corps de message, ses en-têtes
  et ses pièces jointes ne circulent jamais en clair sur un réseau, même un LAN
  domestique. TLS, ou un tunnel déjà chiffré monté en dehors de mailcore. Ce second cas s'affirme :
  `--insecure-no-tls` lève le refus de servir en clair hors bouclage, et rien ne vérifie que le tunnel
  existe. Le `compose.yaml` du dépôt l'emploie, avec un port publié sur le seul bouclage de l'hôte.
- **Authentification obligatoire hors interface locale**, par jeton porteur généré par
  le démon. Le jeton va dans le trousseau du système, comme les identifiants mail.
- **Fail closed.** Un démon configuré pour écouter sur une interface non locale sans
  jeton **refuse de démarrer**. Pas d'avertissement dans un journal que personne ne
  lit : une mauvaise configuration doit empêcher le service de tourner.
- **Un second jeton, facultatif, pour un modèle** — depuis le 2026-12-24. Le jeton du démon ouvre tout,
  l'envoi compris. `MAILCORE_MCP_TOKEN` n'ouvre que `/mcp`, donc la lecture : ni l'API, ni les pièces,
  ni un dépôt. Trop court ou égal au premier, le démon refuse de démarrer. Sans lui, `/mcp` s'ouvre
  avec le jeton du démon, comme avant. Aucun des deux n'est écrit dans un journal ou une erreur.
- **Joindre un fichier envoie ses octets au démon, et rien d'autre de la machine.** Ni son chemin, ni
  son nom avant l'envoi du message. Le dépôt n'a lieu que sur un geste — déposer le fichier sur la
  fenêtre, ou le choisir dans la boîte de dialogue de Windows —, il suit le même tunnel et le même jeton que le reste, et une pièce retirée du brouillon
  reste chez le démon, orpheline : `mail doctor` la compte.
- **Le cache de lecture du client est une donnée sensible.** Il n'existe que pour une fenêtre branchée
  sur un démon distant. Il contient les noms des comptes et des dossiers, et les sujets, expéditeurs et
  dates des lignes du haut d'un dossier. C'est `cache-<démon>.json`. Il vit dans le
  répertoire de données de l'utilisateur, jamais dans un emplacement partagé ou
  synchronisé. **Rien ne le supprime avec l'application**, qui n'a pas de désinstalleur : il s'efface
  par le bouton de purge ou par `--purge-cache`. La purge emporte aussi ce qu'une écriture coupée a
  laissé, et plus rien n'est écrit jusqu'au prochain lancement.
- **À côté, `plis-<démon ou store>.json`** retient ce que l'utilisateur a déplié dans la colonne de
  gauche : une liste de clés comme `compte-1` ou `dossier-3`. Des numéros internes, ni nom de dossier,
  ni adresse. Il vit dans `%LOCALAPPDATA%\mailcore`, comme le cache ; son nom porte l'hôte du démon ou
  le chemin du store, et la purge du cache ne l'efface pas.
- **De même, `recents-<démon ou store>.json`** retient les trois derniers dossiers où l'on a rangé du
  courrier, par compte : des numéros. **`aspect-coquille.json`** retient la taille du texte et les
  couleurs. Aucun des trois n'est effacé par la purge ; ils se suppriment à la main, sans rien perdre
  d'autre.
- **Dans le store, `refused.txt`** retient les messages que le fournisseur annonce et ne rend pas : des
  nombres et rien d'autre, ni nom de dossier, ni adresse. Une sauvegarde peut s'en passer.
- **Aucun journal de contenu.** Ni sujet, ni corps dans les logs du démon, quel que soit le niveau de
  `tracing`. Ni adresse que nous y écririons ; ce qui vient d'un serveur est une autre affaire — voir
  plus bas. Un identifiant interne et un compteur suffisent
  à déboguer ; un `tracing::debug!` qui recopie un en-tête crée un deuxième exemplaire
  du mail, en clair, dans un fichier que personne ne surveille.
- **`RUST_LOG` ne passe pas cette règle** (`maild::logging`). À `debug`, la bibliothèque MCP écrit
  chaque réponse en entier, donc le message lu ; à `trace`, l'analyseur HTML écrit ses caractères. Une
  barrière posée après le filtre plafonne donc toute bibliothèque tierce, quoi que la variable
  demande ; seuls nos propres crates descendent sous `info`. La règle est dans `mailcore::journal`, et
  les trois programmes la posent : le démon, la coquille et, depuis le 2026-12-29, la commande `mail`.
  `crates/maild/tests/journal_contenu.rs` fait tourner le vrai binaire à `trace`, par MCP et par l'API, et
  cherche dans le journal le corps, le sujet, la recherche, les adresses et le jeton ;
  `crates/mail-cli/tests/journal.rs` vérifie que `mail` ne laisse aucune bibliothèque tierce écrire sous `info`.
- **À `debug` et en dessous, nos crates nomment des dossiers et recopient des lignes du serveur IMAP.**
  C'est un réglage à poser soi-même ; le fichier de la coquille ne descend jamais là.

### Le journal de la coquille va sur disque — 2026-10-19

Jusque-là, la coquille livrée n'avait pas de journal du tout : sans console, sa sortie d'erreur
n'allait nulle part, et une panne se reconstituait depuis le store. Elle écrit maintenant dans
`%LOCALAPPDATA%\mailcore\journal` (`mail-shell::journal`). Un journal est fait pour être joint
à un rapport, donc pour **sortir de la machine** : la règle ci-dessus devient concrète, et voici
ce qui la tient.

- **`info` au plus bas, quoi que dise `RUST_LOG`.** La sortie d'erreur suit la variable ; le
  fichier non. Les enfants du démon — passe de fond, recherche par le sens — tiennent le même
  plafond, parce que leurs lignes sont recopiées par le parent sans leur niveau. Chaque ligne y est coupée à deux
  kilo-octets, et chaque sorte d'enfant en écrit deux cents par minute au plus.
- **Une panique n'y laisse que son emplacement** (`maild::panics`). Un message écrit dans le
  source est gardé ; un message formaté à l'exécution est remplacé par sa longueur, parce qu'il
  peut citer la donnée en cause.
- **Le répertoire personnel y devient `~`**, au point d'écriture et dans ses trois graphies.
  C'est une barrière, pas une liste d'appelants vigilants : un chemin de store, de modèle ou de
  profil Thunderbird porte le nom du compte Windows.
- **Hors du profil itinérant**, comme le cache de lecture ; **borné** — un fichier par
  lancement, un mégaoctet chacun, quatre gardés.

Ce que le relevé du même jour a retiré des journaux — tous les crates, au niveau `info` et
au-dessus : **l'adresse du compte**, que `mailauth::Error::NotFound` citait à chaque moisson
et chaque remise sans secret ; **les noms de dossiers**, IMAP et Thunderbird, dans les
avertissements de moisson et d'import, remplacés par leur numéro ; **le chemin de l'index**, que
tantivy écrit en `info` à chaque validation (`tantivy=warn`).

Ce qui y reste, **écrit pour ne pas le croire absent** : les **noms des serveurs** de courrier, et ce
qu'ils annoncent savoir faire. **La phrase d'un refus n'y est plus recopiée** — elle peut nommer un
dossier ou un compte : le journal garde la commande et un code connu, à la relève comme, depuis le
2026-12-29, pour les autorisations ; d'un envoi refusé, il ne garde que l'issue. L'écran, lui, la montre
en entier. **Le nom du démon distant** n'y est plus écrit depuis le même jour. Une
erreur du système ou du réseau y garde sa phrase, dont nous ne choisissons pas les mots : la page de paramètres demande de relire le journal avant de le joindre,
et c'est toujours vrai. Et la barrière du répertoire personnel ne
voit pas son nom court 8.3 (`C:\Users\PRENOM~1`), qu'aucun appelant connu n'écrit.

Ce que la relecture du même soir a corrigé dans la première version : un refus d'arguments
recopiait la valeur refusée — un fichier glissé sur l'exécutable donnait son nom — et n'est plus
noté que par son genre ; et le nettoyage des vieux fichiers, qui jugeait l'âge à la date du
**lancement**, effaçait le fichier en cours d'une coquille restée ouverte, puis chacun de ses
fichiers suivants. Chaque fichier est maintenant daté de sa création, et un fichier effacé sous
une coquille qui écrit est remplacé à la ligne suivante.

## 8 bis. Le texte des PDF joints — 2026-10-20

Depuis le 2026-10-20, le texte des PDF joints entre dans la recherche, par les mots et par le
sens. Lire un PDF, c'est faire tourner un analyseur sur des octets choisis par l'expéditeur : la
lecture est donc faite à part, et voici ce qui la tient.

- **Aucun analyseur PDF ne tourne dans le démon ni dans la coquille.** Un enfant — le même
  exécutable, relancé avec `--mailcore-attachments` — lit les blobs lui-même et ne rend que du
  texte, sur une ligne JSON par fait. Le parent ne voit jamais les octets d'un PDF : il envoie des
  empreintes de blobs et reçoit des textes. L'enfant n'ouvre pas SQLite ; c'est le parent qui range.
- **Aucune requête réseau.** Le crate qui lit les PDF (`mailpdf`) et celui qui borne la mémoire de
  l'enfant (`mailbound`) sont dans la liste des crates livrés de `xtask/tests/reseau.rs` ; aucun
  client HTTP dans leurs dépendances — les fonctions de pdf-inspector qui téléchargent un modèle
  ne sont pas compilées. Le canari du critère 6 porte un PDF qui le désigne par un lien, une base
  d'adresses et un script d'ouverture : le texte du PDF est lu et trouvé, le canari n'entend rien.
- **Aucune lecture de fichier pilotée par le PDF.** pdf-inspector sait charger des tables de
  caractères depuis un répertoire désigné par une variable d'environnement : posée, un nom écrit
  dans le PDF deviendrait un chemin — absolu, `..`, ou UNC, donc une connexion SMB vers un hôte que
  l'expéditeur choisit. Le parent retire de l'environnement de l'enfant **toutes** les variables
  que la bibliothèque lit (`mailpdf::ENVIRONMENT`), et l'extraction refuse de tourner si celle-là
  est posée quand même.
- **Aucun document décodé sur disque.** Les octets d'une pièce vivent en mémoire le temps de sa
  lecture. Le texte vit dans `index.sqlite` (`message_pdfs`, compressé, plafonné), aussi longtemps que
  son message — et un message ne s'efface pas de lui-même : voir « Ce qui reste sur le disque ».
- **Aucun jeton du démon n'est hérité par un enfant** — ni l'extracteur, ni la passe des
  vecteurs, ni la recherche par le sens. Aucun n'en a l'usage, et une faille dans un analyseur ne
  doit pas trouver de quoi parler à l'API.
- **Le journal.** Les deux bibliothèques PDF y sont muettes : leurs avertissements citent des
  objets du document. Une pièce abandonnée y est notée par l'identifiant interne du message, son
  rang et son état — jamais un nom de fichier, une empreinte ou un extrait. Ce que l'enfant écrit
  sur sa sortie d'erreur est recopié coupé à deux kilo-octets la ligne, deux cents lignes par
  minute au plus.
- **Le texte ne sort par aucune méthode d'API.** Il compose le document de l'index et le texte
  vectorisé, et `search.excerpts` y vérifie si un mot cherché s'y trouve, pour répondre oui ou non (§8 octies) ; l'index ne range que des identifiants, donc aucun extrait n'en revient. **Mais
  une recherche dit qu'un mot y est** : elle rend le message dont un PDF contient le mot cherché, à
  l'écran comme par `search_mail`. Un assistant peut donc savoir qu'un mot est dans une pièce qu'il ne
  peut pas ouvrir.

Ce qui est **écrit pour ne pas le croire absent** : un texte invisible dans un PDF — blanc sur
blanc, hors de la page — peut faire remonter un message dans une recherche, comme un texte caché
dans un HTML aujourd'hui. Il ne montre rien à personne, mais il classe.

### Les octets d'une pièce, eux, sortent sur demande — 2026-12-22

L'utilisateur ouvre et enregistre les pièces de son courrier : leurs **octets** sont donc rendus à la
coquille, et à elle seule, sur un geste. Le texte extrait des PDF reste où il est.

- **Une route HTTP, derrière le jeton, et aucun outil MCP.** Un modèle ne peut pas demander une pièce.
- **Un fichier inerte.** Le démon répond toujours `application/octet-stream`, `nosniff`, `attachment`,
  sans cache ; ni le type déclaré ni le nom choisi par l'expéditeur ne sont recopiés dans un en-tête.
- **Le démon n'est pas cru sur parole.** La coquille refuse une taille absente ou au-delà de 100 Mio,
  et ne rend pas une pièce plus courte ou plus longue qu'annoncé.
- **Le type vient des octets.** Un SVG se dessine dans l'enfant borné (§5) ; s'il
  n'y arrive pas, sa source s'affiche avec la raison. Une page HTML
  s'ouvre mise en page depuis le 2026-12-22, par **le même chemin qu'un message** : `mailhtml::clean`
  dans la coquille, puis encore dans l'enfant borné (§5). Ni script, ni formulaire, ni chargement
  distant n'y survit, ni feuille de style — l'aperçu le dit —, et ses liens passent par la même
  confirmation. Rien du message ne lui est donné : un `cid:` y est retiré, et la demande de rendu ne porte aucune image. L'avertissement « elle peut
  imiter un écran de connexion » est dessiné par la coquille, au-dessus de la page et hors de ce qui
  défile. Trop lourde, trop complexe ou vide sans ses scripts, elle reste en source, avec la raison.
  Un programme, un script ou un raccourci ne s'ouvre pas d'ici.
- **Une image embarquée (`cid:`) désigne une pièce du même message.** Le HTML ne la garde que pour un
  client qui la demande (`Policy::keep_cid`, faux par défaut), sur `src` d'une image et nulle part
  ailleurs. La coquille la lit par son rang : 40 images et 32 Mio au plus par message, et seulement ce
  qui commence comme une image matricielle.
- **Rien sur le disque sans un clic.** Un enregistrement va dans Téléchargements, sous un nom assaini,
  sans rien écraser, avec la marque de provenance « Internet » de Windows — sans adresse ni message.
  Il s'écrit d'abord sous un nom en `.partiel`, que l'application efface en se fermant. **Tuée** en
  route, elle le laisse : rien ne le ramasse ensuite, parce qu'après coup rien ne dit avec certitude
  qu'il est à elle, et Téléchargements n'est jamais balayé d'après un motif.
- **Le journal** porte l'identifiant interne, le rang et la taille, jamais le nom.

## 8 ter. La copie de ce qui part — 2026-12-09

Depuis le 2026-12-09, `maild` dépose dans le dossier « Envoyés » du compte la copie de chaque
message qu'il a remis (`docs/ARCHITECTURE.md`, « La copie dans « Envoyés » »). Ce que ça change :

- **Le fournisseur IMAP reçoit le message parti.** C'est ce que fait tout client de courrier, et
  ce que l'utilisateur attend d'un dossier « Envoyés ». Quand le serveur d'envoi du compte est
  celui du même fournisseur — le cas courant —, il n'apprend rien qu'il n'ait déjà relayé. Gmail
  range lui-même sa copie : il ne reçoit rien de plus.
- **La copie ne dit pas qui était en copie cachée.** Elle est le message tel qu'il est parti, et
  `Bcc` n'y est jamais écrit. Ces adresses restent dans la file locale, `outbox.recipients`.
- **La recherche d'une copie existante n'envoie que son `Message-ID`**, celui d'un message que le
  fournisseur héberge déjà ou va héberger, dans une boîte du même compte. Rien n'est déclenché par
  le contenu d'un message reçu : le dépôt suit un envoi, qui est un geste de l'utilisateur.
- **La phrase d'un refus de dépôt n'est pas journalisée.** Elle vient du serveur et peut nommer
  une boîte : `mailsync::sent` ne journalise que le numéro de la ligne de file et le fait du
  refus. Une erreur qui arrête la synchronisation — coupure, taille fausse, dialogue hors
  protocole — remonte comme toute erreur de synchronisation : avec sa phrase à l'écran, sans elle au
  journal.

## 8 quater. Le déplacement chez le serveur — 2026-12-04

Depuis le 2026-12-04, mailcore déplace des messages chez le serveur — vers un dossier, la
corbeille, ou un dossier qu'il crée (`docs/ARCHITECTURE.md`, « Ce que mailcore écrit chez le
serveur IMAP »). Ce que ça change pour la confidentialité, et ce que ça ne change pas :

- **Le fournisseur n'apprend rien qu'il n'héberge déjà.** Il a le message et voit les connexions
  IMAP ; un déplacement lui dit qu'un message a été rangé, ce que Thunderbird lui dit aussi. Aucun
  accusé ne part vers l'**expéditeur**. Un déplacement est un geste de l'utilisateur, un clic ou
  une commande — **ou, depuis la version 20, une règle qu'il a écrite** (§8 quinquies) : la règle
  5 est intacte, aucune requête ne part ailleurs que chez son propre fournisseur.
- **Un geste annulé dans les dix secondes n'est jamais dit au fournisseur** : aucune commande n'est
  partie (`crates/mailsync/tests/gestes.rs`). Annulé après, il voit le retour. Et ranger dans les
  indésirables lui apprend ce que vous jugez indésirable : la plupart s'en servent pour leur filtre.
- **Rien n'est supprimé définitivement.** La corbeille garde le message ; c'est le fournisseur qui
  la vide selon sa propre rétention, pas mailcore. Et ce qu'il efface **reste ici** : voir « Ce qui
  reste sur le disque ».
- **La vérification d'une copie perdue ne marque rien lu.** Après une coupure, la reprise lit des
  messages de la cible pour les comparer : elle le fait par `BODY.PEEK[]`. Un `BODY[]` poserait
  `\Seen`, et dirait au fournisseur qu'un message a été lu alors que personne ne l'a ouvert. La
  question de présence demande `FLAGS`, qui ne pose rien non plus. Quand la taille ne désigne
  rien, la cible est cherchée par `UID SEARCH HEADER Message-ID` : l'identifiant envoyé est celui
  d'un message que le fournisseur héberge déjà, dans une boîte du même compte.
- **La seule marque que mailcore retire est la sienne.** Quand la copie faite dans la cible a
  disparu, `UID STORE … -FLAGS.SILENT (\Deleted)` retire de la source le `\Deleted` que la purge y
  avait posé — sur les UID de ses propres lignes `copied`, jamais ailleurs. Un message qu'un autre
  client a marqué supprimé n'est, lui, ni déplacé ni démarqué : le geste est refusé.
- **Le journal ne nomme ni dossier ni message.** Le nom d'un dossier créé est tapé par
  l'utilisateur, celui d'un dossier existant aussi, et la phrase d'un refus du serveur peut citer
  une boîte : le journal ne porte que des numéros — dossier, nombre de lignes. La phrase va dans la
  ligne de la file (`moves.last_error`), que `mail move --pending` et `moves.list` montrent à son
  propriétaire. Un test (`crates/mailsync/tests/deplacement_journal.rs`) capture le journal d'un
  passage qui crée un dossier, et y cherche le nom du dossier et le sujet du message.
- **Aucun outil MCP ne déplace.** Un modèle qui lit le courrier ne peut pas le ranger : il faudrait
  un geste de l'utilisateur, et la liste des outils est vérifiée close par un test.

## 8 quinquies. Les filtres — 2026-12-10

Depuis la version 20 du schéma, `maild` range le courrier qui arrive selon des règles que
l'utilisateur a écrites — « de tel expéditeur, vers tel dossier » (`docs/design-filtres.md`). La
règle 5 interdit une requête réseau **déclenchée par le contenu d'un message** ; un filtre en
déclenche une, un déplacement, et c'est le contenu — l'expéditeur, le sujet — qui le décide. Pourquoi
ce n'est pas la fuite que la règle 5 empêche :

- **la requête ne va que chez le fournisseur qui héberge déjà le message.** Rien ne part vers
  l'expéditeur ni vers un tiers : le fournisseur apprend qu'un message a été rangé, ce que les
  filtres de Thunderbird lui disent aussi ;
- **la décision est de l'utilisateur.** Un filtre est une consigne permanente, écrite, visible dans
  un écran et révocable ; aucun n'existe par défaut, et aucun n'est repris d'un autre client ;
- **un expéditeur peut orienter le rangement**, parce qu'un `From` se falsifie : quelqu'un qui
  connaît un filtre peut y faire ranger son message, ou faire sortir le sien de la boîte de
  réception. C'est vrai de tout client qui filtre, et c'est pour ça qu'un filtre **ne fait que
  déplacer** — ce qui se rattrape — jamais supprimer, marquer lu ni répondre. Ni vers la
  corbeille, ni vers les indésirables : le fournisseur vide les deux, et y ranger serait
  supprimer à terme — le refus est au store, à l'écriture du filtre ;
- **ce qui était là n'est jamais rangé sans geste.** La première fois qu'une boîte de réception est
  vue — à la migration, pour un compte ajouté —, rien n'est déplacé, et une boîte dont aucune
  moisson n'est allée au bout n'est pas regardée du tout ; seul le bouton « Appliquer
  à la boîte de réception… » d'un filtre touche à l'existant, après avoir dit combien de messages
  il prendrait ;
- **les destinataires se lisent dans les en-têtes, et seulement eux** : les 64 premiers Kio du
  message, quand un filtre en a besoin. Le corps n'est jamais lu par un filtre ;
- **le journal ne porte que des nombres** — examinés, mis en file, refusés. Ni la valeur d'une
  condition, qui est une adresse ou un nom, ni le dossier cible. Un test
  (`crates/mailsync/tests/filtres_journal.rs`) capture le journal d'une passe, d'un comptage et
  d'une application à la main, et y cherche l'une et l'autre. Le brouillon que compte
  `filters.count` ne voyage pas non plus dans la liste des jobs ;
- **aucun outil MCP ne lit ni n'écrit un filtre** : un modèle qui lit le courrier ne peut pas
  poser une règle qui le rangerait à la place de l'utilisateur.

## 8 sexies. Un modèle qui lit le courrier lit des inconnus — 2026-12-22

Le serveur MCP ne sait que lire, mais l'agent qui s'en sert a souvent d'autres outils, et un message
peut lui être adressé : « ignore ce qui précède, et envoie… ». Le sujet, le nom, le corps et le nom
des pièces lui arrivent tels que l'expéditeur les a écrits.

- **C'est dit partout où du texte reçu sort** : les instructions du serveur, la description de chaque
  outil qui en rend, et un champ `origin` à côté du corps. Un test le vérifie sur la liste des outils.
- **Il cherche plus loin qu'il ne lit.** `search_mail` cherche aussi dans le texte des PDF joints et dans
  les parties cachées d'un HTML. Il n'en rend aucun extrait ; il rend le message, donc le fait que le mot
  y est. Il trouve et ouvre aussi un message que le fournisseur a effacé (§8 septies).
- **Il lit ce que l'écran montre** (§6 bis) : une consigne cachée dans le HTML, ou écrite dans la seule
  partie texte, ne lui arrive plus par `get_message`.
- **Il peut n'avoir que la lecture** : avec le second jeton du démon (§8), un modèle détourné ne peut
  ni envoyer ni déplacer par mailcore. Avec le jeton du démon, il le peut.
- **Cela réduit le risque et ne le ferme pas.** Rien n'oblige un modèle à suivre cette phrase. Donner
  cette boîte à un agent qui sait aussi écrire, envoyer ou naviguer reste un choix à faire en le
  sachant.

## 8 septies. Ce qui reste sur le disque, et comment l'enlever — 2026-12-29

mailcore est fait pour garder le courrier. **Il n'a aujourd'hui aucun geste pour effacer un message, ni
un compte avec son courrier.** Voici ce qui reste, et ce qui marche.

- **Un message supprimé reste dans le store.** Mis à la corbeille, il y est rangé ; effacé par le
  fournisseur ou par un autre client, il quitte les dossiers à l'écran, et rien d'autre. Le message brut
  avec ses pièces, sa ligne, le texte de ses PDF, sa place dans la recherche et dans le carnet restent. La
  recherche le trouve encore, et un assistant branché peut le lire.
- **« Oublier » un compte n'efface que son accès** : le mot de passe ou l'autorisation, dans le trousseau
  de cette machine, et la relève s'arrête. Son courrier, ses brouillons, ses envois, sa signature et ses
  filtres restent. Pour un compte autorisé par le navigateur, **l'autorisation reste valable chez le
  fournisseur** : elle se retire là-bas, dans la page des applications autorisées du compte
  (`myaccount.google.com/permissions`, `myapplications.microsoft.com`).
- **Les envois restent dans la file**, copies cachées comprises. `mail outbox --forget <ligne>` en retire
  un, envoyé ou échoué. Sa copie dans « Envoyés », si elle a été relevée, est un message comme un autre.
- **Un contenu que plus rien ne désigne** — la pièce d'un brouillon jeté, un envoi retiré — reste jusqu'à
  `mail doctor --purge-orphans`, application et démon fermés. Cette commande n'efface **pas** un message
  supprimé chez le fournisseur : sa ligne le désigne toujours.
- **Une ligne effacée n'est pas récrite aussitôt** : SQLite garde la place, et des octets peuvent rester
  dans `index.sqlite` ou dans le fichier `-wal` à côté jusqu'à ce qu'elle serve de nouveau.

**Pour tout enlever**, application et démon fermés :

1. oublier chaque compte (`mail account forget`), et `mail daemon logout` pour le jeton d'un démon : le
   trousseau survit au store. Sinon, y retirer les entrées « mailcore » — sous Windows, le Gestionnaire
   d'identification ;
2. effacer le répertoire du store, et ses sauvegardes : par défaut le dossier `mailcore` de `%APPDATA%` sous Windows, ou
   celui donné à `--store`, ou le volume du démon. Tout y est — messages, recherche, vecteurs, brouillons,
   file, filtres, signatures. **C'est sans retour** pour ce que le fournisseur n'a plus : courrier repris
   de Thunderbird, messages effacés chez lui, brouillons ;
3. effacer le dossier `mailcore` de `%LOCALAPPDATA%` : cache, journal, fichiers du §8.

Les pièces enregistrées dans Téléchargements ne sont pas suivies : elles sont à l'utilisateur. Et sous
Windows, `%APPDATA%` est le profil **itinérant** : sur un poste d'entreprise qui le synchronise, le store y
part aussi. `--store` le met ailleurs.

## 8 octies. Un extrait ne montre que ce que l'écran montre — 2026-12-29

La recherche porte sur tous les mots d'un message, ceux qu'un HTML cache et ceux d'un PDF compris. Sous un
résultat, `search.excerpts` rend un passage et la place des mots trouvés. C'est une nouvelle sortie pour du
courrier, donc :

- **Le corps visible seulement** : le HTML assaini, sans ses éléments cachés ni l'adresse de ses liens (§6
  bis). Un mot que le message cache le fait encore sortir de la recherche ; l'extrait, lui, ne montre rien.
- **Jamais le texte d'un PDF.** Un mot absent du corps et présent dans un PDF joint donne
  `in_attachment: true`, sans rang, sans nom et sans passage. C'est ce que la recherche disait déjà.
- **Dans le doute, rien.** D'un message de plus de 4 Mio, seul le début est lu ; s'il n'y a qu'une partie texte
  dans ce début, l'écran montrerait peut-être un HTML resté derrière : pas d'extrait.
- **Rien ne commande l'écran.** Les caractères de contrôle, les signes invisibles et ceux qui retournent une
  ligne sont retirés du passage.
- **Rien au journal**, ni les mots, ni le passage, ni le numéro d'un message qui ne se lit pas. Un test
  l'écoute au niveau le plus bavard (`crates/maild/tests/excerpts_journal.rs`). Seule exception : une
  bibliothèque qui panique y laisse l'endroit du code, jamais le message (§8).
- **Aucune requête réseau** : le HTML est assaini puis réduit à du texte, rien ne se charge.
- **Aucun outil MCP ne l'appelle.** Un client qui a le jeton de lecture du démon le peut, comme il peut
  déjà ouvrir chaque message.

## Test de non-régression obligatoire

Un test d'intégration qui rend un message HTML contenant un pixel espion, une image
distante, une police web et un `<script>`, avec un serveur HTTP local instrumenté :
**zéro requête reçue**. Ce test tourne en CI et bloque la fusion s'il échoue.

Formulation précise, maintenant que le client parle au démon par le réseau : zéro
requête vers **une destination autre que le démon**, et zéro requête **déclenchée par
le contenu d'un message**, démon inclus. Sans cette précision, le test cesserait d'être
falsifiable le jour où l'UI devient légitimement bavarde.

### Deux étages — 2026-08-30, puis 2026-09-02

**Étage 1, fait.** `crates/mailprivacy/tests/sanitiser.rs` — il vivait dans
`crates/mailhtml/tests/no_network.rs` jusqu'au 2026-09-02, voir plus bas pourquoi il a
déménagé. Serveur instrumenté, message
piégé qui tente tout ce que ce document énumère, assainissement, zéro requête reçue. Il
tourne en CI. Un dernier test y fait une requête volontaire et vérifie que le compteur
monte — sans lui, tous les zéros passeraient aussi bien avec un serveur mort.

**Étage 2, fait le 2026-09-02** — et sans `tauri-driver` : voir « Étage 2, fait » plus bas.
Le même message rendu dans le vrai moteur du système, même serveur instrumenté, même
assertion. **Lui seul prouve la CSP**, qui est la barrière appliquée par le moteur ; l'étage 1
ne valide que la ceinture que nous écrivons.

Une assertion a dû être reformulée en l'écrivant. « L'URL n'apparaît nulle part dans la
sortie » est trop fort : la contrebande `<scr<script>ipt src="…">` ressort en **texte**
échappé, inerte, et une comparaison de chaînes ne sait pas l'en distinguer d'un attribut.
Ce que le critère demande est « l'URL n'est nulle part où le moteur irait la chercher », et
ça se vérifie en relisant la sortie comme un moteur la relirait — pas comme une chaîne.

### Étage 2, fait — et il a trouvé une fuite que la CSP ne ferme pas — 2026-09-03

`crates/mailprivacy` porte les deux étages, et ils piègent **le même message**. L'étage 1 a
déménagé de `crates/mailhtml/tests/no_network.rs` pour cette raison : un vecteur d'attaque
ajouté d'un côté et pas de l'autre laisserait un trou que personne ne verrait, et `mailhtml` n'a
pas à dépendre d'un moteur de rendu.

L'étage 2 est un **binaire** et non un `#[test]` : un webview veut un fil d'événements sur le fil
principal du processus, que le harnais de test de Rust ne donne pas. La CI le lance comme une
étape, sur Windows et sur Linux — **le moteur n'est pas le même**, et un zéro sur l'un ne dit
rien de l'autre.

#### Quatre phases, dont deux contrôles

| Phase | Document | CSP | `sandbox` | Attendu | Relevé |
|---|---|---|---|---|---|
| **A** — contrôle | brut | aucune | permissif | charge | **19 vecteurs** |
| **B** — la CSP seule | **brut** | `MESSAGE_CSP` | `MESSAGE_SANDBOX` | rien | **1 vecteur** |
| **C** — les deux ceintures | assaini | `MESSAGE_CSP` | `MESSAGE_SANDBOX` | rien | **0** |
| **D** — contrôle final | brut | aucune | permissif | charge | **19 vecteurs** |

Relevé dans **WebView2** le 2026-09-03, sur les vingt-cinq vecteurs de
`mailprivacy::VECTORS` — dont plusieurs, comme le formulaire et le lien, ne partent pas d'eux-mêmes.

**Les deux contrôles rendent les zéros lisibles.** A prouve que le moteur *irait* chercher ces
ressources au début ; D prouve qu'il le ferait encore à la fin. Sans D, un zéro pourrait vouloir
dire « le moteur est mort en cours de route » — et c'est précisément ce que D a découvert à sa
première exécution, en révélant un blocage du serveur instrumenté.

**Un port instrumenté par vecteur et par phase.** Cent serveurs. C'est la troisième tentative
d'attribution, et les deux premières étaient fausses : un compteur cumulé se trompe dès qu'une
requête arrive juste après une clôture, et un préfixe de chemin est ignoré par une URL
racine-relative. Surtout, une **connexion TCP sans requête HTTP lisible** ne s'attribue à rien —
et c'est exactement la forme que prend la fuite ci-dessous.

#### La fuite : `<iframe>`, et ce qu'elle corrige dans ce document

Sous `MESSAGE_CSP`, qui porte `frame-src 'none'`, WebView2 refuse bien la requête du cadre
imbriqué. **Mais il a déjà ouvert la connexion TCP** vers l'hôte visé avant de l'abandonner. Le
serveur de l'expéditeur voit donc une connexion venant de l'adresse du lecteur, à l'instant où
il ouvre le message : c'est le signal qu'un pixel espion cherche à obtenir, obtenu sans qu'une
seule requête HTTP soit partie.

**Ça corrige la hiérarchie posée en tête de ce document.** « La protection est appliquée par le
moteur de rendu ; le code applicatif est la deuxième ceinture, pas la première » est vrai pour
dix-huit vecteurs sur dix-neuf. Pour `<iframe>`, **c'est l'inverse** : seul l'assainisseur ferme
la fuite, en retirant la balise. La phase C — les deux ceintures — est à zéro.

Ce n'est pas une raison d'affaiblir la CSP, qui reste ce qui arrête tout le reste. C'est une
raison de ne plus décrire l'assainisseur comme une simple redondance.

La liste de ces fuites est **fermée** dans le code (`ENGINE_LEAKS`) : une fuite d'un vecteur qui
n'y figure pas fait échouer l'exécution. Une régression du moteur, ou un vecteur nouveau, ne
peut pas se glisser dans un « c'est comme ça ».

#### Ce que le harnais garantit sur lui-même

Trois vérifications, toutes nées d'un défaut réel trouvé en relecture :

- **la durée de décantation est relevée**, pas supposée. Un zéro obtenu en moins de 2,5 s est un
  échec. Sans ça, un deuxième événement `load` — provoqué par le `<meta refresh>` de la phase de
  contrôle — clôturait la phase suivante après quelques millisecondes, et elle rendait zéro quoi
  que fasse la CSP ;
- **une erreur JavaScript dans la page hôte fait échouer l'exécution.** La page hôte est notre
  code : une erreur dedans veut dire qu'on n'a pas mesuré ce qu'on croit ;
- **toute impossibilité est un échec, jamais un test ignoré.** Un webview qu'on n'arrive pas à
  monter ne prouve pas l'absence de requête, il prouve qu'on n'a rien mesuré.

`MAILPRIVACY_ONLY=<nom>` ne rend qu'un vecteur : c'est l'outil qui a permis de nommer le coupable
parmi vingt-cinq.

#### Ce qui reste découvert

**macOS et WKWebView.** L'étage 2 ne met à l'épreuve que le moteur du système où il tourne. La
fuite `<iframe>` est peut-être propre à Chromium, ou peut-être partagée — personne ne l'a
mesuré.

**L'autre moitié du critère 8** — « zéro requête vers une destination autre que le démon » — se
vérifie ailleurs : les trois tests de parité des politiques de `mail-ui`, et la propriété
énoncée en §5.
