# Architecture

## Le principe : un démon, des coquilles

Le cœur ne vit pas dans l'application graphique. Il vit dans un **démon local sans
interface** qui synchronise, stocke, indexe et expose. Tout le reste — l'UI, un LLM,
une CLI — n'est qu'un client de ce démon. Démon veut dire ici un **service**, pas forcément un
processus à part : dans l'installation ordinaire, la coquille l'embarque.

```
                   ┌──────────────────────────────┐
                   │  maild  (headless, Rust)     │
                   │                              │
   IMAP ───────────▶  sync ─▶ store ─▶ index      │
                   │            │        │        │
                   │            ▼        ▼        │
                   │      ┌───────────────────┐   │
                   │      │  API locale       │   │
                   │      │  + serveur MCP    │   │
                   │      └─────────┬─────────┘   │
                   └────────────────┼─────────────┘
                                    │
              ┌─────────────────────┼─────────────────────┐
              ▼                     ▼                     ▼
      mail-shell (egui)        LLM via MCP            mail-cli
      coquille native      Claude Code / Desktop    scripts, debug
      (mail-ui / Tauri
       garde le même rôle)
```

Conséquences, et c'est pour ça qu'on le fait :

- **Un LLM accède au mail sans que l'UI tourne.** Le démon est le seul processus
  nécessaire. C'est la vraie réponse à « AI-native » : l'IA n'est pas une fonction
  dans l'app, elle est un client de premier rang, au même titre que l'UI.
- **L'UI démarre vite** parce que sa première image n'attend que SQLite. L'index plein texte
  s'ouvre dans un fil (`Mailbox::open_in_background`), et le modèle de la recherche par le sens
  attend une première recherche.
- Le démon peut tourner sur une machine dédiée, allumée en permanence, et y faire le
  travail lourd — sync continue, indexation, embeddings — pendant que le poste de
  travail n'a qu'à afficher.
- Plusieurs frontends coexistent sans se marcher dessus.

### Deux déploiements

**Local.** Le service est embarqué dans la coquille : un seul processus, ni socket ni jeton. Un client
MCP, lui, démarre `maild` en processus fils et lui parle par stdio. C'est le déploiement par défaut
d'une installation neuve, et celui qu'un contributeur obtient sans rien configurer.

**Distant.** Le démon sur une machine dédiée, les clients ailleurs sur le réseau
local. Même protocole, transport différent. Il existe depuis la phase 1 : le serveur MCP devait être
joignable depuis un poste qui n'héberge pas le démon, sinon sa validation n'aurait valu que pour un
cas d'usage qu'on n'a pas. Les comptes, leurs secrets et le modèle restent alors sur la machine du
démon.

### Le compromis à assumer

En déploiement distant, l'UI dépend du réseau pour **tout**, y compris la simple
navigation dans une liste. Sur un LAN (~1 ms) c'est indolore ; à travers un WAN ça ne
l'est plus. Deux conséquences, et la première n'est pas optionnelle :

- L'UI garde un **cache de lecture local** — les métadonnées de la liste, jamais les
  corps. Il existe pour deux raisons : rester à 60 fps quand chaque page de liste est
  un aller-retour réseau, et rester navigable quand le démon est lent ou injoignable.
  C'est un détail d'implémentation du front, jamais une seconde source de vérité :
  il est jetable, reconstruit depuis le démon, et jamais consulté pour un corps de
  message.
- Les images `cid:` d'un message — les pièces jointes affichées en ligne — sont
  demandées au démon, comme toute pièce. Sans effet sur la garantie
  de `docs/PRIVACY.md` (rien ne sort vers l'extérieur, le démon n'est pas Internet),
  mais avec un effet sur la latence : le texte s'affiche d'abord, la page mise en forme ensuite.

## Workspace

```
mailcore/
├── crates/
│   ├── mailcore/      lib   modèle, store, dédup, index, API de requête
│   ├── mailhtml/      lib   CSP, assainissement, blocs, détection de traceurs
│   ├── mailimport/    lib   mbox Thunderbird → store
│   ├── mailmcp/       lib   serveur MCP exposant mailcore
│   ├── mailapi/       lib   contrat JSON-RPC des clients non-MCP
│   ├── maild/         bin   le démon : store + API + MCP + tâches de fond
│   ├── mail-cli/      bin   la commande `mail` : comptes, import, envoi, rangement, diagnostic
│   ├── mail-shell/    bin   **la coquille native egui** — l'interface livrée
│   ├── mail-ui/       bin   coquille Tauri — gardée, plus lente au démarrage
│   ├── mailsmtp/      lib   composition RFC 5322, file d'envoi, client de soumission
│   ├── mailcal/       lib   lecture d'une invitation (RFC 5545), sans dépendance externe
│   ├── mailvec/       lib   le modèle d'embeddings local et la passe de vectorisation
│   ├── mailpdf/       lib   le texte d'un PDF joint, lu dans un enfant
│   ├── mailbound/     lib   la borne de mémoire d'un enfant — le seul `unsafe`
│   ├── mailview/      lib   le rendu fidèle d'un mail HTML, dans un enfant borné
│   ├── mailprivacy/   bin   les deux étages du critère 8, message piégé compris
│   ├── mailsync/      lib   IMAP → store : client, moisson, TLS
│   ├── mailfake/      lib   serveur IMAP de test, sait répondre faux
│   └── mailauth/      lib   mots de passe et OAuth2, trousseau
├── xtask/             bin   mesure des critères d'acceptation
├── tools/pdf-runner/  bin   le banc qui a choisi l'extracteur PDF, hors du workspace
└── docs/
```

Quatre sondes jetables — `mail-spike-native`, `mail-spike-software`,
`mail-spike-webview`, et `mail-spike-richtext` pour l'éditeur riche — ont servi à isoler le
plancher de démarrage de chaque pile graphique. Elles restent dans l'arbre parce qu'un chiffre
qu'on ne peut plus refaire n'est pas un chiffre.

### Quatre processus enfants

Lire un PDF, dessiner du HTML ou une image, charger un modèle : rien de tout ça ne tourne dans le démon ni
dans la fenêtre. C'est le **même exécutable relancé** avec un argument interne : rien de plus à installer, et
aucune version à accorder.

| Argument | Ce qu'il fait | Pourquoi à part |
|---|---|---|
| `--mailcore-vectorise` | calcule les vecteurs, en fond, par passages | un modèle ne tient pas à côté d'une fenêtre dans le budget mémoire |
| `--mailcore-search` | répond à la recherche par le sens, et reste chaud cinq minutes | la même raison ; et aucune recherche n'attend son démarrage |
| `--mailcore-attachments` | lit le texte des PDF joints, sans ouvrir SQLite | un analyseur de PDF lit des octets écrits par un inconnu |
| `--mailcore-view` | dessine un mail HTML, une image, un SVG (`mailview`) | la même raison ; coquille native seulement |

- **Les deux derniers sont bornés** en mémoire par le système (`mailbound`) avant
  de recevoir quoi que ce soit, et en temps processeur. Windows et Linux savent poser cette borne.
  Ailleurs, macOS compris, l'enfant est refusé : pas de texte de PDF, pas de mise en page.
- **Aucun n'hérite des jetons du démon.** L'enfant de rendu va plus loin : son environnement est une
  liste blanche, juste de quoi trouver les polices du système.
- **La mort d'un enfant n'emporte que sa tâche.** Le message reste lisible en texte, la recherche
  répond par les mots.
- **Un exécutable qui embarque le service doit appeler l'aiguillage en tête de son `main`** :
  `maild::vectors::Launch::dispatch` pour les trois premiers, `mailview::dispatch` pour le quatrième.

### La coquille écrit deux choses sans passer par l'API — 2026-09-11

Tout ce que `mail-shell` affiche vient de `mailapi`. Deux exceptions, et elles suivent la même
règle : **ce qui ne doit pas traverser une frontière de processus n'a pas de méthode.**

| ce qui est fait localement | ce qui ne doit pas traverser |
|---|---|
| `Link::stage` — ranger une pièce jointe | un **chemin de fichier** : le donner à l'API donnerait la lecture de n'importe quel fichier à qui détient le jeton |
| `crate::settings` — déclarer un compte | un **secret** : une méthode `accounts.add` ferait écrire dans le trousseau de la machine du démon, et transporterait le mot de passe pour y arriver |

La page de paramètres **lit** aussi le store directement, et c'est le même raisonnement pris
dans l'autre sens : `accounts.list` ne rend ni hôte ni port — critère 7 de `docs/PHASE-3.md` —
et l'élargir pour faire marcher un écran local donnerait l'infrastructure de lecture de
quelqu'un à tout client distant.

Conséquence assumée : en mode `--daemon`, la page refuse d'écrire et dit pourquoi. C'est
exactement ce que fait déjà `mail account …` avec le même drapeau.

**Deux coquilles, une seule livrée.** `mail-shell` démarrait en 174–180 ms et `mail-ui` en
466–536 ms quand le choix s'est fait, et le critère 1 en demande moins de 400. La coquille Tauri est
gardée : elle est le seul endroit où une CSP de moteur de rendu est mise à l'épreuve. Elle n'a pas
suivi la coquille native : elle liste, lit et cherche, sans écrire ni ranger. Les deux sont clientes du **même** `mailapi`, donc aucune logique
n'existe en double.

`mailhtml` existe séparément parce que ses barrières servent deux appelants qui ne se
connaissent pas : `mailcore` compte les traceurs à l'ouverture d'un message, le front assainit avant
le rendu. Sans crate partagé, la chaîne CSP et la liste blanche `ammonia` existeraient
en deux copies — exactement le point de défaillance unique que `docs/PRIVACY.md` cherche
à écarter.

`mailapi` existe séparément de `mailmcp` pour la même raison inversée : les deux exposent
le même cœur, mais à deux publics qui ne veulent pas les mêmes données. Un modèle veut une
date lisible et se passe des drapeaux ; une interface veut des secondes Unix, des curseurs
de pagination et l'état lu/non-lu. Le protocole est commun, la forme ne l'est pas —
fusionner les deux ferait payer à chaque client les besoins de l'autre. `mailapi` est aussi
la dépendance que les clients tirent : les mêmes types écrivent les réponses côté démon et
les relisent côté UI, donc un champ renommé casse à la compilation.

`xtask` existe parce que les critères de `docs/PHASE-1.md` sont à mesurer, pas à estimer,
et que l'outillage est en Rust comme le reste.

`mailcore` ne dépend d'aucun toolkit UI, d'aucun client réseau, d'aucun serveur.
C'est la règle qui rend tout le reste remplaçable.

## Le store

```
<data_dir>/
├── blobs/<aa>/<bb>/<hash>        message RFC 5322 brut, compressé zstd
├── index.sqlite                  métadonnées, références, fils, comptes, files d'attente (+ -wal, -shm)
├── search-2/                     index tantivy
├── search/                       index d'avant la recherche tolérante, s'il existe
├── vectors.bin                   un vecteur par message, si un modèle est installé
├── model/, model-bert/           le modèle : tables statiques, ou transformeur (`mail model install`)
├── *.lock                        verrous entre processus : présence, envoi, déplacements, index, vecteurs, PDF
├── outbox.sending                le numéro du message en cours de remise
├── refused.txt                   messages que le serveur ne rend pas : que des nombres, une sauvegarde peut s'en passer
└── tmp/                          temporaires d'écriture, même volume que blobs/
```

Ce qui ne se refait pas : `blobs/` et `index.sqlite`, qui porte aussi les brouillons, les filtres, les
signatures et les files. L'index et les vecteurs se recalculent. Les secrets ne sont pas là : ils
vivent dans le trousseau du système.

### blobs

Clé = **BLAKE3 des octets RFC 5322 bruts**, en hex, shardé sur 2 octets.
Écriture atomique : temporaire hors de l'arborescence des blobs mais **sur le même volume**
(`<root>/tmp/`), `fsync`, `rename`. Le même volume est ce qui rend le `rename` atomique ;
un temporaire dans le répertoire système du même nom ne le serait pas. Un blob n'est jamais
modifié — seulement créé, ou supprimé, sur demande (`mail doctor --purge-orphans`), quand plus rien ne le désigne.

La dédup logique (même `Message-ID` mais en-têtes `Received` différents) se fait au
niveau de l'index, pas du blob. On ne perd jamais d'octet reçu.

Le hash porte sur les octets **tels que stockés**. À l'import d'un mbox : séparateur exclu,
*From-mangling* dé-échappé, en-têtes propriétaires du client d'origine retirés. Sans
ça, le même message importé depuis deux dossiers donnerait deux blobs et la dédup ne
servirait à rien.

L'accès aux blobs passe par un trait, avec le système de fichiers pour seule
implémentation en phase 1. Un blob immuable adressé par contenu est exactement le
modèle d'accès d'un stockage objet, donc une implémentation S3 reste possible plus
tard — mais elle ne sera jamais le défaut : l'import écrit des centaines de milliers
de petits objets, et le surcoût par requête y est ce qui décide.

### Une seule frontière à ne jamais franchir

Hors tests et outillage de mesure, aucun code en dehors de `mailcore::store` et `mailcore::index` ne sait quel moteur est
dessous. `query.rs` rend des types de `model.rs`, jamais un `rusqlite::Row`, jamais un
document tantivy. C'est ce qui rend le choix du moteur révisable : si une mesure
condamne SQLite, on remplace un module, pas le projet.

### index.sqlite

Schéma 20 (`SCHEMA_VERSION`). Une version plus récente le migre à l'ouverture, sans retour ; un
programme plus ancien refuse ensuite de l'ouvrir. Les raisons de chaque table sont écrites à côté de sa
migration, dans `store/migrations.rs`.

- `accounts(id, kind, display_name)`, plus les serveurs de réception et d'envoi, la mise en pause et la
  signature — jamais un secret ;
- `folders(id, account_id, path, kind)`, plus ce que le serveur en a dit (`uidvalidity`, `uidnext`,
  `highest_modseq`), la dernière moisson allée au bout (`synced_at`) et le repère des filtres ;
- `messages(id, blob_hash, message_id, thread_id, date, from_addr, from_name,
   subject, size, has_attachments)` — pas de `flags` ici : ils appartiennent à la
   référence, parce que le même contenu peut être lu dans un dossier et non lu dans un
   autre. S'y ajoutent des drapeaux de suivi — `contacts_counted`, `indexed`, `thread_link`,
   `vectorised`, `attachments_scanned`, `filtered` —, une révision du texte des pièces (`attach_rev`)
   et un fait dérivé, `subject_norm` : ce qui permet aux passes dérivées d'avancer après une moisson
   au lieu de tout refaire.
- `refs(message_id, folder_id, date, flags)` — **la table qui tue la duplication.**
  Un message dans `INBOX` et dans `[Gmail]/Tous les messages` = 1 ligne `messages`,
  2 lignes `refs`.
- `threads(id, root_message_id, subject_norm, last_date, message_count)`
- `message_references(message_id, rfc822_id)` — ce que chaque message cite. Elle existe
  pour la question que les blobs ne savent pas poser sans être tous relus : **qui répond
  à ce message ?** La réponse est dans les en-têtes des *autres*.
- `remote_uids` — où chaque message se trouve chez le serveur, une ligne par copie, avec les drapeaux
  que le serveur donne ; `refs.flags` en est dérivé ;
- `flag_pushes`, `moves`, `outbox` — ce qu'il reste à dire au serveur : une marque lu ou non lu, un
  déplacement, un envoi. La vue `shown_refs` est `refs` moins ce qu'un déplacement en attente cache :
  c'est elle que les listes lisent ;
- `drafts` et `draft_attachments` — les brouillons, à part de `outbox` : la file décide ce qui part
  chez quelqu'un ;
- `contacts` — le carnet, tiré du courrier ;
- `message_pdfs` — le texte lu dans les PDF joints ;
- `filters` — les règles de rangement.

`journal_mode=WAL`, `synchronous=NORMAL`. WAL est ce qui permet aux clients de lire
pendant que le démon écrit — prérequis de « l'UI ne bloque jamais ».

### search-2/

tantivy sur `subject`, `body`, `from`, `to`, `folder`, `date`, plus quatre champs tolérants — sans
accents, sans pluriels — qui rattrapent ce que les mots exacts manquent. Le corps est
aplati en texte à l'indexation, texte des PDF joints compris ; on stocke les postings, pas le
contenu — il se relit depuis le blob. `search/`, l'index d'avant, est tenu à jour tant qu'il existe :
`docs/design-recherche-mots.md`, § 4.

Limite connue : le champ `folder` est écrit à l'indexation. Un message déplacé ensuite se cherche encore
sous son ancien dossier, jusqu'à une réindexation.

### vectors.bin

Un vecteur par message, calculé **sur la machine** par un modèle que l'utilisateur installe lui-même :
vectoriser par une API ferait sortir tout le courrier. Sans modèle, rien ne manque d'autre que la
recherche par le sens. La recherche fusionne le classement des mots et celui du sens. Les mesures, et les
deux critères non tenus, sont dans `docs/PHASE-4.md`.

## L'API du démon

Protocole : JSON-RPC 2.0, le même que MCP — une seule couche de sérialisation à
maintenir. Contrat dans le crate `mailapi`, transports dans `maild`. En lecture seule en
phase 1, elle écrit depuis la phase 3 : envoyer, ranger, marquer lu. Un client qui détient le jeton
peut donc tout ce que peut l'utilisateur — les outils MCP, eux, ne font que lire. Cette table et
`mailapi::method::ALL` sont comparées par `xtask/tests/promesses.rs`.

| Méthode | Ce qu'elle rend |
|---|---|
| `server.hello` | version, protocole, révision, disponibilité de la recherche, nombre de messages |
| `server.methods` | la liste des méthodes servies |
| `folders.list` | les dossiers de tous les comptes, avec compteurs |
| `messages.page` | une page de liste, avec le curseur opaque de la suivante |
| `messages.inbox` | la même, pour toutes les boîtes de réception réunies ; chaque ligne porte son dossier |
| `messages.get` | un message ouvert : en-têtes, corps en texte — celui que l'écran montre, l'adresse d'un lien après son texte ; `quote` le donne sans ces adresses, s'il diffère —, pièces jointes listées |
| `messages.thread` | le fil d'un message |
| `messages.mark_read` / `messages.mark_unread` | marque un message, ici puis chez le serveur |
| `messages.stage_part` | range une pièce reçue au magasin, pour la joindre à un autre message |
| `messages.move` | met un déplacement en file, corbeille comprise — `docs/design-deplacement.md` |
| `messages.file` / `moves.undo` | range un lot, tous comptes confondus, avec un reçu et dix secondes de retenue ; annule d'après ce reçu |
| `moves.list` / `moves.cancel` / `moves.retry` | la file des déplacements, et ses deux sorties |
| `moves.cancel_many` / `moves.retry_many` | les mêmes sorties, pour un groupe de lignes |
| `moves.attention` | les déplacements refusés, ou pas partis depuis deux minutes |
| `filters.list` / `filters.save` / `filters.delete` / `filters.reorder` | les filtres d'un compte — `docs/design-filtres.md` |
| `filters.apply` / `filters.count` | applique un filtre à l'existant, ou compte ce qu'il prendrait ; rendent un job |
| `messages.source` | les octets RFC 5322 d'un message reçu, rendus lisibles |
| `outbox.send` | met un message en file ; le facteur du démon l'envoie |
| `outbox.list` | la file d'envoi, états compris |
| `outbox.cancel` / `outbox.retry` / `outbox.decide` | les trois sorties de la file : pas parti, échoué, douteux |
| `outbox.reopen` / `outbox.discard` | un envoi refusé revient en brouillon, ou se jette |
| `outbox.source` | les octets **qu'on a composés**, tels qu'ils ont été remis au `DATA` — voir `docs/PRIVACY.md` §6 bis |
| `search.query` | recherche, par les mots et par le sens |
| `search.excerpts` | où les mots d'une recherche se trouvent dans vingt messages au plus, hors du verrou de la boîte (`docs/PRIVACY.md`, §8 octies) |
| `semantic.status` | où en est la recherche par le sens |
| `accounts.list` | les comptes, et lesquels peuvent envoyer — ni hôte, ni port |
| `accounts.signature` / `accounts.set_signature` | lit et écrit la signature d'un compte |
| `contacts.complete` | complète un début de destinataire |
| `drafts.list` / `drafts.save` / `drafts.delete` | les brouillons |
| `store.stats` | l'état du store |
| `store.revision` | la révision courante |
| `store.wait` | attend qu'elle change — l'abonnement |
| `jobs.sources` | les profils que l'opérateur autorise à importer |
| `jobs.start` | met une tâche de fond en file : `import`, `index`, `thread`, `contacts`, `sync` |
| `jobs.list` / `jobs.get` | les tâches connues, avec leur progression |
| `jobs.cancel` | demande l'arrêt d'une tâche |

Toutes non bloquantes côté client. `server.hello` répond en un aller-retour à tout ce qu'un
client doit savoir pour s'ouvrir : c'est ce que le critère 1 exige quand le démon est au bout
du réseau.

### L'abonnement est un long-poll sur une révision, pas un flux poussé

`store.wait` est la forme que le déploiement a imposée. Un canal interne au démon —
`broadcast`, `notify` — manquerait ce qu'écrit un **autre processus** : `mail import`, `mail index`
ou `mail move` lancés sur le même store, invisibles du démon.

Ce que le démon peut observer, c'est le store : `PRAGMA data_version`, qui change dès qu'une
**autre** connexion valide une écriture ; le compte des écritures de sa propre connexion, que
`data_version` ne voit pas ; la date de `meta.json` de l'index tantivy et l'état de son ouverture ; le
message en cours de remise (`Mailbox::revision`). Le tout
forme un jeton de révision **opaque et sans ordre** — deux révisions se comparent par
égalité, « différente » veut dire « relis ». Le client la présente, le démon répond aussitôt
si elle a bougé, sinon il relève toutes les 250 ms jusqu'au délai demandé.

### Transports et authentification

Deux transports, une seule règle qui les sépare : **le démon ne sert du mail sans
authentification que sur une interface qu'il est seul à pouvoir atteindre.**

| Transport | Authentification | Chiffrement |
|---|---|---|
| stdio | permissions du système de fichiers | sans objet |
| TCP | jeton porteur, obligatoire | TLS, obligatoire hors bouclage — sauf `--insecure-no-tls` |

`--insecure-no-tls` est l'opérateur qui affirme qu'une barrière extérieure au démon chiffre ou isole :
un tunnel, ou un conteneur dont le port n'est publié que sur le bouclage. Le démon ne peut pas le
vérifier. Sans cette option, une écoute en clair hors bouclage refuse de démarrer.

Un certificat sans sa clé, ou l'inverse, refuse aussi de démarrer (`Config::validate`) : quelle que soit
l'adresse, et même avec `--insecure-no-tls`. Quelqu'un a voulu chiffrer, et servir en clair à la place
ne se verrait pas.

**Une connexion est bornée avant d'avoir montré son jeton** (`api::gate`) : trente secondes pour envoyer
ses premiers en-têtes, une heure de repos entre deux requêtes, deux cent cinquante-six connexions à la
fois. Au-delà, une nouvelle est refermée aussitôt.

En TCP, les deux protocoles cohabitent sur le même port — `/mcp` et `/api`, plus `/attachments`
pour les octets d'un fichier à joindre — derrière la **même** fonction d'authentification. Le jeton du
démon ouvre tout ; `MAILCORE_MCP_TOKEN`, facultatif, n'ouvre que `/mcp`. Chaque jeton a son routeur, et
une route nouvelle exige le jeton du démon. En stdio il faut
choisir (`maild stdio --protocol mcp|api`) : il n'y a qu'un flux d'entrée, et rien dans un
message ne dirait auquel des deux protocoles il appartient.

**Un client distant joint un fichier en déposant ses octets — depuis le 2026-12-08.**
`POST /attachments` reçoit le contenu au fil de l'eau, jusqu'à 100 Mio, et rend son empreinte ; l'envoi
désigne ensuite la pièce par cette empreinte, comme toujours. Aucun chemin ne traverse, un dépôt coupé
ne range rien, et la boîte n'est pas verrouillée pendant que les octets arrivent. Côté coquille, un
message n'est pas envoyable tant qu'une de ses pièces voyage, et une pièce ne rejoint que la fenêtre
qui l'a demandée (`mail-shell::drafting`).

**Il lit une pièce reçue en demandant ses octets — depuis le 2026-12-22.**
`GET /messages/{id}/attachments/{rang}` rend le fichier, sous le rang que `messages.get` a listé. Toute
réponse de cette route porte `x-mailcore-attachment`, refus compris : c'est ce qui distingue une pièce
absente d'un démon trop ancien, qui répond `404` lui aussi — ou `200` avec la page du front. Côté
coquille, les pièces voyagent sur leurs propres fils, deux au plus, et reviennent sur leur propre canal
(`mail-shell::fetching`).

**`maild` s'arrête sur `SIGTERM` ou `Ctrl-C` — depuis le même jour** (`Service::stop`). Il cesse de
servir, annule le job en cours, ferme ses veilles `IDLE`, et attend la fin d'un envoi en cours : le
couper laisserait un message dont personne ne sait s'il est parti. Un superviseur doit donc lui
laisser cinq minutes ; sans envoi, l'arrêt prend quelques secondes. Un second signal arrête tout de
suite.

**Le choix décide aussi de qui écrit — depuis le 2026-10-30.** Un store a un écrivain :
l'application (le démon embarqué de la coquille), ou un démon complet, `maild http` ou
`maild stdio --protocol api` — eux migrent le schéma, moissonnent, veillent en `IDLE`, vident la
file d'envoi et font les passes de fond. `maild stdio --protocol mcp`, le défaut, est un
**lecteur** : la boîte est ouverte par `Mailbox::open_reader`, et rien d'autre n'est monté. C'est le
processus qu'un client comme Claude Code lance de lui-même, à côté de l'application qui tourne
déjà ; jusque-là il montait tout le démon, et lancé sur le corpus de mesure, il l'a migré de façon
irréversible et y a lancé moisson et passes de fond. Le lecteur :

- **ne migre jamais** : un schéma plus ancien est refusé, avec ce qu'il faut faire — ouvrir le store
  une fois avec l'application ou la commande `mail` ;
- **ne crée rien** : ni la racine, ni `blobs/`, ni `tmp/`, ni index ; un store absent est une
  erreur qui le nomme, un index plein texte absent ou illisible laisse la boîte sans recherche —
  jusqu'à ce que l'application le crée ou le répare : une recherche le rouvre si l'index a
  changé depuis l'essai précédent, sans quoi le lecteur répondrait « aucun résultat » pendant
  toute la session de son client ;
- **n'écrit rien**, et c'est tenu au point d'ouverture : SQLite en lecture seule au niveau du système,
  `query_only`, pas de point de contrôle à la fermeture ; les blobs et les fichiers de verrou
  refusent d'écrire ; l'index tantivy est ouvert par un répertoire qui refuse toute écriture et le
  verrou de l'écrivain, et qui prend celui des lecteurs sur une ouverture en lecture — tantivy
  l'ouvre en écriture, ce qui laissait sans recherche un store protégé en écriture.

Ce qui bouge sur le disque est ce que SQLite écrit pour coordonner un lecteur WAL : `-shm`, et
`-wal` créé vide s'il manquait. Rien d'autre — `crates/maild/tests/mcp_lecture.rs` le relit
octet pour octet sur le vrai binaire.

**Correction : la socket locale nommée n'existe pas.** Ce document décrivait le transport
local comme un *named pipe* sur Windows et une socket Unix ailleurs. stdio couvre le même
besoin sans code spécifique à la plateforme — le client démarre le démon en processus fils et
parle sur les flux qu'il vient d'ouvrir, avec les mêmes garanties. Ce qu'une socket nommée
apporterait de plus est un démon **déjà lancé** auquel plusieurs clients se rattachent : un
vrai besoin, mais de service installé, pas de phase 1.

Le démon **refuse de démarrer** s'il est configuré pour écouter sur une interface non
locale sans jeton. Fail closed : une mauvaise configuration doit empêcher le service
de tourner, pas exposer une boîte mail en clair sur un réseau.

Le jeton est généré par `maild token`, qui l'affiche et n'écrit rien ; un jeton de moins de trente-deux
caractères est refusé. **Côté client**, il est stocké dans le trousseau du système — jamais dans un
fichier de configuration ni dans une variable d'environnement (`docs/PRIVACY.md`, section 7). **Côté
démon**, il arrive par `MAILCORE_TOKEN` : jamais par un argument, qui se lirait dans la liste des
processus. Les variables d'environnement sont listées dans `docs/UTILISATION.md`.

Le déploiement recommandé pour l'accès distant reste un tunnel déjà chiffré et
authentifié, monté en dehors de mailcore (WireGuard, tunnel SSH). Il ramène le cas
distant au cas local et réduit à zéro la surface d'attaque que nous écrivons
nous-mêmes. Le TLS du transport TCP est la ceinture pour qui ne veut pas de tunnel,
pas une invitation à exposer le démon sur un réseau hostile.

### Les tâches de fond, et pourquoi elles passent par l'API

Importer, indexer et reconstruire les fils sont des **écritures**, et elles prennent des
minutes. Elles ne peuvent donc ni bloquer une requête, ni exiger un shell sur la machine du
démon — sinon la première action de tout utilisateur, importer son profil, serait
inaccessible dans le déploiement distant.

Un **fil du système dédié**, un job à la fois. SQLite n'a qu'un écrivain ; sérialiser n'est
pas une commodité, c'est la seule façon d'éviter que deux tâches se disputent le verrou ou
qu'une indexation lise un store en mouvement.

La tâche ouvre **sa propre** connexion. Le mode WAL autorise un écrivain et des lecteurs
simultanés, donc l'API et MCP continuent de servir pendant l'import — c'est ce qui rend vraie
la règle « l'UI ne bloque jamais sur un import ». Et parce que l'écriture vient d'une autre
connexion, `PRAGMA data_version` change pour les lecteurs : `store.wait` réveille les clients
sans qu'on ait ajouté de mécanisme.

**Un client ne nomme jamais un chemin.** Les profils importables sont déclarés par l'opérateur
au démarrage (`--profile`, répétable, vide par défaut) ; un client choisit un rang. Sans cette
règle, quiconque détient le jeton ferait lire n'importe quel fichier de la machine du démon,
rangé dans le store puis relisible par `search.query`. Le démon n'a aucun moyen de savoir ce
qui est légitime ; l'opérateur, si.


## La copie dans « Envoyés » — 2026-12-09

Remettre un message par SMTP n'en laisse aucune trace chez le serveur IMAP : c'est le client qui
range sa copie. Depuis le 2026-12-09, `maild` le fait, par `APPEND` — la seconde écriture que le
serveur IMAP reçoit, après le drapeau `\Seen`. Le code est `mailsync::sent` ; les règles qui le
tiennent :

- **Le dépôt est une étape de la synchronisation du compte**, après `ENABLE` et avant
  `LIST-STATUS`, sur la même session. Le facteur parle SMTP et ne dépose rien : après un envoi
  réussi, il met une synchronisation du compte en file (`watch::trigger`, coalescée comme une
  annonce `IDLE`). La moisson qui suit le dépôt relit « Envoyés », donc la liste locale montre la
  copie dès ce passage ; et chaque synchronisation reprend ce qui reste à déposer.
- **La décision est rangée à part de l'envoi** : `outbox.filed` (`SCHEMA_V18`) — `filed`,
  `server`, `nowhere`, `refused`, ou `before` pour tout ce qui était parti avant la migration,
  qu'aucun passage ne dépose donc rétroactivement. Une copie refusée ne touche ni `state`, ni
  `last_error`, ni `resendable` : un message parti ne devient jamais « à renvoyer » parce que sa
  copie n'a pas pu être rangée. Une décision ne se reprend pas — `filed IS NULL` est dans le
  `WHERE`.
- **Jamais deux copies.** Avant tout `APPEND`, la copie est cherchée dans « Envoyés » par
  `UID SEARCH HEADER Message-ID "<id>"`, chevrons compris — sans eux, la recherche est une
  sous-chaîne et `<1@x>` trouverait `<11@x>`. Un `OK` perdu laisse la ligne en attente, et c'est
  cette question qui empêche la seconde copie au passage suivant. Un message dont le `Message-ID`
  ne se lit pas ou ne se cherche pas n'est jamais déposé.
- **Gmail range lui-même** ce qui passe par son SMTP : un serveur qui annonce `X-GM-EXT-1` reçoit
  `server`, jamais d'`APPEND`. Ailleurs, la cible est **le** dossier de rôle « Envoyés » que la
  découverte a rangé ; zéro ou plusieurs, c'est `nowhere` — rien n'est deviné par un nom.
- **Le littéral est synchronisant, et jamais plus long que l'annonce.** `{n}` et pas `{n+}` : un
  refus — quota, dossier en lecture seule — arrive avant le message, pas après des mégaoctets. Le
  client n'écrit jamais un octet au-delà de `n` : un excédent qui commencerait par une fin de
  ligne ferait ranger un message tronqué, puis lire sa suite comme une commande. Une taille
  fausse abandonne la copie et la connexion. Les octets partent tels quels, sans le doublement
  des points de SMTP, et `\Seen` posé.
- **Les erreurs sont triées.** Un refus est compté (cinq, `FILING_REFUSALS`, puis `refused`) et
  le passage continue sur la même connexion : un dépôt raté ne fait jamais manquer une arrivée.
  Une coupure remonte sans rien compter ; un dialogue hors protocole compte un refus et remonte.
- **Oublier une ligne partie renonce à sa copie**, et la copie ne porte pas `Bcc` : le blob est
  ce qui est parti, et `Bcc` n'y est jamais écrit.

## Ce que mailcore écrit chez le serveur IMAP — le déplacement, 2026-12

Trois sortes d'écritures, et rien d'autre : le drapeau `\Seen` (poussé depuis la phase 3), la
copie d'un envoi dans « Envoyés » (`APPEND`, section précédente), et le **déplacement** d'un
message vers un autre dossier du même compte — un dossier existant, la corbeille, ou un dossier
créé pour l'occasion. **Jamais une suppression
définitive** : « supprimer » est un déplacement vers la corbeille, et la vider reste un geste fait
hors de mailcore. La conception, les fenêtres de coupure et les tests sont dans
`docs/design-deplacement.md` ; voici les règles qui tiennent le code.

- **Le geste est une ligne du store, le serveur l'apprend ensuite.** `Store::request_moves` écrit
  la table `moves` (`SCHEMA_V19`) ; la vue `shown_refs` retire aussitôt le message de la liste
  source ; le pré-passage de chaque synchronisation (`mailsync::moves::push_account`, après
  `discover`, avant le dépôt dans « Envoyés » et `LIST-STATUS`, le `\Seen` de la source d'abord) le pousse. Ni l'interface ni
  `messages.move` n'attendent le réseau — règle 3 —, et l'intention survit à un redémarrage.
- **Jamais une purge de boîte.** `EXPUNGE` et `CLOSE` purgent tout ce qui porte `\Deleted`, y
  compris ce qu'un autre client y a marqué — Thunderbird tourne en parallèle. Le chemin est
  `UID MOVE` (RFC 6851) ; à défaut `UID COPY`, `\Deleted` sur **nos** UID, puis `UID EXPUNGE` sur
  **nos** UID (RFC 4315, `UIDPLUS`). Ni l'un ni l'autre : refus avant toute commande. Le client
  IMAP n'a aucune méthode qui enverrait `EXPUNGE` ou `CLOSE`, et chaque test de
  `crates/mailsync/tests/deplacement.rs` vérifie qu'aucun n'est au journal du serveur — sauf son
  contrôle inverse, qui en envoie un exprès pour prouver que la vérification peut tomber.
- **Une ligne ne part que sous sa validité**, comparée avant toute écriture à celle que rend le
  `SELECT` de la source : celle du store **et** celle de la ligne — deux barrières, dont chacune
  suffit seule. À la renumérotation, l'intention suit son message, comme une marque `\Seen`.
- **Un état incertain se tranche en demandant, jamais en refaisant.** Chaque prise — `moving`,
  `copying` avec un témoin `UIDNEXT` de la cible — est validée **avant** la commande qu'elle
  décrit. La reprise demande : la source a-t-elle encore l'UID ? Sinon c'est fait. La cible a-t-elle,
  au-dessus du témoin, une copie de même taille et de même empreinte ? Alors c'est copié. Un second
  `UID COPY` ne part jamais avant cette question.
- **Un `OK` ni un état local ne remplacent la question** — la relecture du 2026-12-04. Une ligne
  `copied` revérifie sa copie dans la cible avant chaque purge ; absente, la marque `\Deleted` de
  la source est retirée **puis** la ligne revient à `pending` (`Store::release_copied`). Après un
  `OK` à `UID MOVE` ou à `UID EXPUNGE`, la présence se redemande ; seul ce que le `COPYUID` cite
  se purge dans le passage, le reste après vérification au passage suivant. Un `SELECT` répondu `[READ-ONLY]`, ou une copie source qui porte le `\Deleted` d'un
  autre client, est un refus avant toute écriture.
- **Une copie qu'on ne retrouve pas n'est pas absente** — la seconde relecture du même jour.
  Seul l'UID connu de la copie, parti sous la même validité, dit l'absence ; une recherche par
  contenu — taille, puis `Message-ID` avec les mêmes octets exigés — qui ne trouve rien laisse la
  ligne `copied` attendre, sans purge ni nouvelle copie. C'est la seule ligne prise que
  `--cancel` retire : elle ne porte jamais notre `\Deleted`, et une copie peut rester dans la
  cible, ce que la phrase dit.
- **Seul un refus tranche.** Un `NO` à la commande d'une ligne la rend `refused` — elle se relance
  sans doublon chez un serveur conforme —, sauf ce que le serveur a déplacé quand même : la
  RFC 6851 §3.3 permet à un `MOVE` d'échouer au milieu d'un ensemble, chaque message déplacé ou
  intact. Après un `NO` à `UID MOVE`, la présence est donc redemandée, et un UID parti se termine.
  Une ligne `copied` n'est jamais refusée. Toute autre erreur laisse les lignes dans leur état et
  arrête le passage.
- **Un seul pousseur par store**, sous `moves.lock`, pris sans attendre : la coquille et
  `mail move` sur le même store ne copient pas deux fois.
- **Une annulation tient pendant une remoisson**, et n'est dite « rendue » qu'à la fin. Après une
  renumérotation, les lignes du dossier ne vivent qu'en mémoire chez celui qui moissonne ; annuler
  avance un compteur du message (`messages.filtered`), et la ligne ne revient pas s'il a bougé. Une
  ligne que la poussée avait commencée revient quand même : seul le serveur sait où elle en est.
- **Gmail** : un dossier y est une étiquette. Le chemin est `UID MOVE`, jamais le repli, dont la
  purge suit un réglage du compte qu'on ne lit pas ; sortir de « Tous les messages » ne se fait que
  vers la corbeille, et une vue (`\All`, `\Flagged`, `\Important`) n'est pas une cible. C'est la
  documentation de Gmail, pas une mesure.

Exposé par `mail move` et par quatre méthodes du démon — `messages.move`, `moves.list`,
`moves.cancel`, `moves.retry` —, et pour une interface `messages.file`, `moves.undo`,
`moves.attention`, `moves.cancel_many`, `moves.retry_many` : par lots, avec dix secondes pour annuler
sans que le serveur en sache rien (`docs/design-deplacement.md`). **Aucun outil MCP ne déplace** : la liste des outils est close, et un
test le vérifie.

## Les filtres — 2026-12-10

Un filtre est une règle écrite par l'utilisateur — des conditions sur l'expéditeur, les
destinataires ou le sujet, « toutes » ou « l'une », et un dossier cible du même compte — que `maild`
applique au courrier qui **arrive**. Il ne fait que demander un déplacement, par le chemin de la
section précédente : aucune commande IMAP de plus, et rien d'autre que ranger. Conception :
`docs/design-filtres.md` ; confidentialité : `docs/PRIVACY.md` §8 quinquies.

- **Une arrivée est une copie de la boîte de réception au-dessus du repère**
  (`folders.filter_mark`, sous la validité `folders.filter_validity`), **dont le message n'a jamais
  été examiné** (`messages.filtered`, `SCHEMA_V20`). Le repère choisit les candidats, le drapeau
  dit la vérité : « un message neuf dans le store » serait faux chez Gmail, où « Tous les
  messages » est moissonné avant `INBOX`. Un message remis dans la boîte de réception — par un geste
  vers elle, ou après qu'un filtre l'a rangé — porte le drapeau et n'en ressort pas.
- **La première vue d'une boîte de réception pose le repère et ne déplace rien** — à la migration,
  pour un compte ajouté —, et elle attend une moisson allée au bout (`folders.synced_at`) : une
  première moisson coupée laisse le début de l'historique, et le reste passerait pour des
  arrivées. L'existant ne bouge que par `filters.apply`, qui dit d'abord combien.
- **Ni la corbeille ni les indésirables en cible** : le fournisseur les vide, et un filtre ne
  supprime jamais (`Store::save_filter`).
- **La passe vit dans le job de synchronisation de `maild`**, après la moisson
  (`mailcore::filters::update`). Bornée par le plus grand UID présent à son début ; le premier
  filtre qui correspond, dans l'ordre de `position`, gagne ; un message déjà promis à un
  déplacement n'est pas candidat — un filtre ne remplace jamais la cible d'un geste. Ce qu'elle met
  en file est poussé par une seconde synchronisation du compte, dans le même job : le courrier se
  range sans attendre l'échéance suivante. Un échec de la passe ne fait pas échouer la moisson.
- **Un filtre qui échoue se voit sur le filtre, et le message reste visible.** Un refus à la mise
  en file se compte sur la ligne `filters` ; un refus à la poussée reste une ligne `moves` en
  `refused`, qui porte son filtre (`moves.filter_id`) et que `shown_refs` ne cache pas.
- **Les destinataires se lisent dans les 64 premiers Kio du blob**, et seulement si un filtre
  actif du compte en a besoin. Un en-tête malformé ne correspond à rien et n'arrête pas la passe.
- **Le journal ne porte que des nombres**, vérifié par `crates/mailsync/tests/filtres_journal.rs`.

Exposé par six méthodes du démon — `filters.list`, `filters.save`, `filters.reorder`,
`filters.delete`, `filters.apply`, `filters.count` — et par la rubrique « Filtres » des
« Paramètres » de la coquille. `filters.count` compte ce qu'un filtre pas encore écrit prendrait, sans rien écrire :
de quoi décider de l'écrire. `filters.apply`
**met un job en file** (`Kind::FilterApply`) et rend ce job, dont le bilan chiffré arrive dans
`Job::filter` : lire les destinataires de toute une boîte se compte en secondes, et servi en ligne
sous le verrou de la boîte, ce temps-là était pris à tous les clients.
**Aucun outil MCP** ne lit ni n'écrit un filtre.

## Le serveur MCP

Exposé par `maild`, en stdio (client sur la même machine) **et** en HTTP streamable
(client distant). Crate `rmcp`. **Les deux transports existent** parce qu'un serveur
MCP joignable uniquement en stdio n'est utilisable que par un client qui tourne à côté
du démon, ce qui exclut le déploiement distant décrit plus haut.

Le transport HTTP suit la même règle que l'API : jeton porteur et TLS obligatoires
hors interface locale, refus de démarrer sinon.

Outils exposés : `search_mail`, `get_thread`, `get_message`, `list_folders`,
`get_contact_history`. **Tous en lecture seule**, alors que l'API écrit depuis la phase 3 : ce que lit un
modèle est écrit par des inconnus, et un message peut lui demander d'agir (`docs/PRIVACY.md`,
§ 8 sexies). La liste est close, et un test la vérifie. Un client distant devrait recevoir
`MAILCORE_MCP_TOKEN`, qui n'ouvre que `/mcp`.

**Chaque outil rend un objet**, décrit par un `outputSchema` de type `object` : c'est ce que MCP
exige, et un client strict — le SDK Python officiel — refuse toute la liste dès qu'un outil s'en
écarte. `get_message` rend `{ "message": … }`, `null` dedans s'il n'existe pas ; `list_folders`
rend `{ "folders": […], "count": n }`. Un test de `mailmcp` vérifie la règle pour chaque outil.

En stdio, **le processus aussi est en lecture seule**, pas seulement ses outils : voir
« Transports et authentification ». En HTTP, les outils sont servis par le démon complet, qui
écrit — c'est lui l'écrivain de ce store.

Ce qui part vers un modèle est du **texte assaini** (`mailhtml`), jamais du HTML brut :
un corps de message est du contenu écrit par un inconnu, et les injections de prompt
dans les mails existent. Les pièces jointes sont listées, jamais renvoyées.

**Le serveur MCP a été le premier frontend, avant l'UI.** Il a permis d'éprouver le cœur sur un corpus
réel sans avoir écrit une ligne d'interface.

## Threading

`jwz` classique : `In-Reply-To` + `References`, repli sur sujet normalisé
(`Re:`, `RE:`, `TR:`, `Fwd:`) quand les en-têtes manquent. Problème résolu depuis
longtemps, l'implémenter fidèlement plutôt que l'inventer.

Deux passes, **une seule règle** — `mailcore::thread::partition`. La reconstruction voit
tout le store ; la passe qui suit une moisson ne voit que le **voisinage** du message qui
arrive, et ce voisinage est fermé : aucune arête du graphe n'en sort, donc y rejouer la
règle donne le même découpage. C'est la différence avec le carnet et l'index, qui se
contentent d'un drapeau par ligne : un fil se calcule à partir de messages qui arrivent
*après* celui qu'on traite, donc « incrémental » y veut dire « recalculer le voisinage
touché », jamais « ne regarder que le nouveau ».

## Dépendances retenues

| Rôle | Crate |
|---|---|
| Parsing MIME | `mail-parser` |
| Assainissement HTML | `ammonia` |
| Hash | `blake3` |
| Compression | `zstd` |
| Index métadonnées | `rusqlite` (bundled) |
| Recherche plein texte | `tantivy` |
| MCP | `rmcp` |
| Async | `tokio` |
| CLI | `clap` |
| Serveur HTTP du démon | `axum` |
| TLS | `rustls`, et `axum-server` pour le transport distant |
| Interface native | `egui` + `eframe` |
| Rendu d'un mail HTML | `blitz-dom`, `parley` |
| Images et SVG | `image`, `resvg` |
| Texte des PDF | `pdf-inspector`, sur `lopdf` |
| Modèle d'embeddings local | `candle-core`, `tokenizers` |
| Dates et fuseaux | `jiff` |
| Trousseau du système | `keyring` |
| Logs | `tracing` + `tracing-subscriber` |
| Erreurs | `thiserror` (libs) / `anyhow` (bins) |

IMAP, SMTP et la composition MIME sont écrits ici (`mailsync`, `mailsmtp`) : les crates pressentis en
phase 1 n'ont pas été pris. Le test `xtask/tests/promesses.rs` vérifie que chaque crate nommé dans la table
est bien dans `Cargo.lock`.

Pas d'OpenSSL : `rustls` évite une dépendance système à installer sur trois
plateformes, et le démon n'a pas besoin d'interopérer avec un parc existant.

## Le front

### La coquille livrée est native — décidé le 2026-09-02, mesuré le 2026-09-03

**Le raisonnement d'origine, plus bas, choisissait Tauri ; ses raisons tenaient, et une mesure les a
tranchées dans l'autre sens.** Le webview coûte à lui seul ~290 ms à créer, avant toute
donnée, sur une machine au repos. Le critère 1 en accorde 400 au démarrage entier. La
coquille Tauri se mesure à 466–536 ms, la coquille native egui à **174–180 ms**.

`crates/mail-shell` est donc l'interface livrée. Autre gain, à côté du démarrage : aucune
chaîne d'outils JavaScript pour construire l'application.

**Tauri reste dans l'arbre** : c'est le seul endroit du projet où une CSP de moteur de rendu est mise à
l'épreuve, et c'est ce qui a permis de découvrir la fuite `<iframe>` de WebView2. Les deux coquilles
sont clientes du même `mailapi`.

### Comment un message est dessiné — texte d'abord, mise en page ensuite

La coquille native a d'abord rendu tout message en texte et en rectangles, sans moteur de rendu. C'était
sûr et rapide, mais une lettre à tables imbriquées y perdait sa forme. Il y a maintenant deux rendus :

1. **Le texte**, tout de suite, dans la fenêtre : `mailhtml::sanitize`, puis `mailhtml::blocks`. Aucun
   code capable d'émettre une requête n'est sur ce chemin. C'est aussi le repli.
2. **La mise en page**, quand elle arrive : le crate `mailview` dessine le HTML assaini avec Blitz, un
   moteur HTML et CSS écrit en Rust, sans JavaScript, dans l'enfant `--mailcore-view`. La fenêtre reçoit
   des images et des zones de liens, jamais du HTML. La touche `M` passe de l'un à l'autre.

La garantie de `docs/PRIVACY.md` tient par construction dans le premier cas. Dans le second, elle tient à
trois choses : le HTML est toujours assaini, dans l'enfant ; le moteur ne reçoit que les images portées
par le message, et toute autre demande est refusée ; aucun client HTTP n'est dans ses dépendances, ce que
`xtask/tests/reseau.rs` vérifie. L'enfant est borné, et sa mort ramène au texte.

**La coquille native ne charge jamais une image distante**, et n'a pas de bouton pour le faire. Elle
montre leur emplacement. Les images jointes au message, elles, s'affichent.

Les pièces jointes suivent la même séparation : une image, un SVG ou une page HTML jointe se dessine
dans l'enfant, jamais dans la fenêtre.

### Le raisonnement d'origine, conservé

*Il date du 2026-08-31 et vaut pour la coquille Tauri.*

**Tauri v2.** Motif : afficher fidèlement le mail HTML quand le mail en a besoin,
ce qu'aucun toolkit Rust natif ne savait faire alors. Le webview est ici un moteur de rendu
de document, pas un framework applicatif — la logique reste dans le démon.

Bénéfice secondaire, et il est important : le confinement du contenu hostile est
**appliqué par le moteur** via CSP et `sandbox`, pas par du code applicatif qu'on
pourrait oublier de faire tourner. Voir `docs/PRIVACY.md`.

Le front web doit rester utilisable tel quel dans un onglet de navigateur, servi par
le démon. Tauri est un emballage, pas une dépendance de conception.

### Framework front : Solid — décidé le 2026-08-31

Léger et sans VDOM. La liste de messages est virtualisée à la main — c'est le seul morceau
de front qui demande du soin, et c'est lui qui a décidé du choix.

**Solid plutôt que Svelte**, à égalité par ailleurs. Le cadrage habituel « Svelte =
compilateur, Solid = signaux » est périmé : Svelte 5 est aussi à base de signaux. Ce qui
reste différent, et qui tranche ici, c'est le recyclage de lignes. `<Index>` est clé par
**position** : les quarante lignes visibles restent les mêmes nœuds DOM et leur contenu
change par signal. `<For>`, clé par identité, crée et détruit des nœuds en défilant. Le
premier est exactement le motif qu'on veut, et il s'écrit sans contorsion.

Ce qu'on perd : le CSS scopé par composant de Svelte, remplacé par des fichiers CSS
ordinaires — pour un thème aussi dépouillé, ce n'est pas un sacrifice — et un écosystème
plus grand, dont on n'utilise à peu près rien (pas de bibliothèque de composants, pas de
gestion d'état, les signaux suffisent).

**Pas de React**, et la raison n'est pas la mode :

- **Le critère 2.** À 16,7 ms par image, une mise à jour d'état qui ré-exécute des fonctions
  de composant et réconcilie l'ensemble visible travaille contre nous à chaque image. C'est
  faisable, mais le chemin rapide consiste à *sortir React de la boucle* — refs et mutation
  DOM directe — donc à l'adopter pour l'écarter là où le travail est difficile.
- **La granularité des mises à jour.** L'application entière consiste à observer le store et
  à en refléter les changements : un message marqué lu, un tick de progression, un
  `store.wait` qui réveille le client. Avec des signaux, chacun touche ce qu'il concerne et
  rien d'autre. Avec React, chacun est un `setState` qui re-rend un sous-arbre sauf
  discipline de mémoïsation soutenue — et cette discipline se relâche toujours.
- **On n'utiliserait aucune de ses forces.** Server components, SSR en flux, transitions
  concurrentes, écosystème de composants : une fenêtre, trois panneaux, un démon local et un
  thème fait main n'en ont aucun usage. Et React attire un gestionnaire d'état, une couche
  de requêtes, un routeur — ce qui travaille contre « coquille mince et remplaçable ».

Ce qui **n'est pas** un argument, pour être honnête : la taille du bundle. 40 Ko de plus
s'analysent en quelques millisecondes, et le coût dominant du démarrage à froid est
l'initialisation du webview. React ne mettrait pas le critère 1 en danger.

Le coût de la décision, lui, est réel : mailcore est destiné à être publié, et beaucoup plus
de gens savent écrire du React que du Solid. Deux choses l'atténuent — le front est petit et
volontairement remplaçable, et Solid c'est du JSX, donc quelqu'un qui vient de React est
opérationnel vite, moins le piège « les composants ne tournent qu'une fois ».

## Phases

Les quatre sont closes. Chaque journal porte ses critères, ses mesures et ce qui a échoué, à sa date.

1. **Cœur + MCP + lecteur local** (`docs/PHASE-1.md`) — import mbox, store, index, recherche, serveur MCP
   (stdio **et** HTTP authentifié), puis UI. Aucun réseau *mail* : le seul réseau de la
   phase 1 est celui entre le démon et ses propres clients.
2. **Sync** (`docs/PHASE-2.md`) — IMAP + OAuth2 Google/Microsoft. Lecture d'abord.
3. **Écriture** (`docs/PHASE-3.md`) — rédaction, réponse, SMTP, carnet, signature, invitations reçues.
4. **Recherche par le sens** (`docs/PHASE-4.md`) — un vecteur par message, calculé sur la machine.
   Close avec deux critères non tenus, le 1 et le 8 : la synonymie en français reste hors de portée des
   deux familles de modèles essayées.

Le tri automatique, le résumé de fil et la rédaction assistée sont restés dehors : ils traitent un
message à la demande, donc un consentement y a un sens qu'il n'a pas pour une passe sur tout le courrier.

Après les phases sont venus la copie dans « Envoyés », le déplacement chez le serveur, les filtres, le
texte des PDF et le rendu mis en page : ce document et les `docs/design-*.md` les décrivent.
