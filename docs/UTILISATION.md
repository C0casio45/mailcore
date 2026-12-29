# Se servir de mailcore

Trois programmes, tous compilés depuis les sources :

| Programme | Crate | Rôle |
|---|---|---|
| `mail-shell` | `mail-shell` | l'application : une fenêtre, et le service embarqué dedans |
| `mail` | `mail-cli` | la ligne de commande : comptes, import, diagnostic, envoi, déplacement |
| `maild` | `maild` | le service sans fenêtre : pour une autre machine, ou pour un client MCP |

```
cargo build --release --package mail-shell --package mail-cli --package maild
```

L'application seule suffit pour lire son courrier. Le pourquoi de cette séparation est dans
[`ARCHITECTURE.md`](ARCHITECTURE.md).

Chaque programme décrit toutes ses options avec `--help` ; ce guide donne l'essentiel, pas la liste
complète. Une exception : sous Windows, `mail-shell` compilé en `--release` n'a pas de console, donc
son aide ne s'affiche pas dans un terminal.

## Où vont les données

**Le store** porte tout le courrier. Par défaut : `%APPDATA%\mailcore\data` sous Windows,
`~/.local/share/mailcore` sous Linux. `--store` ou `MAILCORE_STORE` en choisit un autre. Son contenu,
fichier par fichier, est dans [`ARCHITECTURE.md`](ARCHITECTURE.md#le-store).

**Les mots de passe et les jetons** n'y sont pas : ils vont dans le trousseau du système. Copier le
store ne copie donc aucun secret. Une copie se fait programmes arrêtés.

**L'application** garde quelques fichiers à elle dans `%LOCALAPPDATA%\mailcore`
(`~/.local/share/mailcore` sous Linux) : son journal, la taille du texte, les dossiers dépliés, et,
branchée sur un démon distant, un cache des sujets et des expéditeurs.

**Une version plus récente migre le store à l'ouverture, sans retour.** L'ancienne refuse ensuite de
l'ouvrir. Copier le store avant de changer de version.

## Ajouter un compte

Dans l'application : « Paramètres », « Comptes », « Ajouter un compte… ». Si Thunderbird est installé,
ses serveurs et ses adresses sont proposés. Aucun mot de passe n'y est lu.

En ligne de commande, la réception et l'envoi se déclarent à part :

```
mail account add --host imap.exemple.invalid --username moi@exemple.invalid
mail account list
mail account submission --account 1 --host smtp.exemple.invalid
mail sync
```

- Le secret se tape quand la commande le demande. Il ne se passe **jamais** en argument : un argument
  reste dans l'historique du terminal et se voit dans la liste des processus.
- Le serveur d'envoi n'est jamais déduit de celui de réception. `mail account list` en suggère un,
  et c'est à vous de l'écrire : une erreur enverrait le message au mauvais endroit.
- `--security tls` est le défaut, `starttls` l'autre choix. Il n'y a pas de mode en clair.
- `--auth oauth2` demande `--client-id` : Google et Microsoft ne délivrent de jeton qu'à une
  application déclarée, et cette application est **la vôtre**. Sans `--client-id`, la commande donne les
  étapes. Le chemin Microsoft n'a jamais été essayé contre un vrai serveur.
- `mail account probe` dit ce que le serveur sait faire, sans rien écrire.
- `mail account forget` oublie le secret et met le compte en pause. Le courrier déjà reçu reste.

## Importer un profil Thunderbird

```
mail import --profile <profil> --dry-run
mail import --profile <profil>
mail index
mail thread
```

Le profil est ouvert en lecture seule. `--dry-run` compte sans rien écrire. Les flux RSS et les comptes
retirés de Thunderbird sont écartés ; `--include-feeds` et `--include-orphans` les reprennent.
L'application propose le même import dans « Paramètres », « Entretien ».

Un message importé n'a pas de copie connue chez le serveur : il se lit et se cherche, mais il ne se
déplace pas.

## L'application

« Paramètres » a cinq rubriques : Général, Comptes, Filtres, Clavier, Entretien.

| Touche | Geste |
|---|---|
| `J` `K`, ou `↓` `↑` | message suivant, précédent |
| `Entrée` | ouvrir le message choisi |
| `/`, ou `Ctrl F` | rechercher |
| `C` · `R` · `A` · `F` | écrire · répondre · répondre à tous · transférer |
| `Ctrl Entrée` | envoyer |
| `E` · `Suppr` · `D` | archiver · corbeille · déplacer |
| `X`, `Ctrl` clic, `Maj` clic | choisir plusieurs messages |
| `Ctrl Z` | annuler le dernier rangement |
| `U` | lu, non lu |
| `M` | mise en page, ou texte |
| `V` · `S` · `←` `→` | aperçu d'une pièce · l'enregistrer · pièce voisine |
| `Échap` | revenir en arrière |

**Ranger.** Le message quitte la liste au clic. Le serveur ne l'apprend que dix secondes plus tard :
annulé avant, le geste ne lui a jamais été dit. Annulé après, le message revient. Un refus du serveur
remet le message à sa place, avec la raison.

**Envoyer.** Le message entre dans une file et part après dix secondes, le temps de l'annuler. S'il
échoue, il attend et se réessaie. Si la liaison se coupe pendant l'envoi, personne ne sait s'il est
arrivé : la « Boîte d'envoi » le dit, et **rien ne le renvoie à votre place**.

**Filtrer.** Un filtre regarde l'expéditeur, les destinataires ou le sujet, et déplace vers un dossier
du même compte. Il ne vise que ce qui arrive ; pour le reste, « Appliquer à la boîte de réception »
annonce d'abord le nombre de messages. Ni la corbeille ni les indésirables ne peuvent être la cible.
Voir [`design-filtres.md`](design-filtres.md).

**Joindre.** Le bouton ouvre le sélecteur de fichiers sous Windows. Ailleurs, on dépose le fichier dans
la fenêtre.

## Chercher

`mail search`, l'application et le serveur MCP lisent la même syntaxe :

| Requête | Trouve |
|---|---|
| `facture plombier` | d'abord les messages qui ont les deux mots tels quels, puis leurs autres formes, puis ceux à qui il manque un mot |
| `"devis signé"` | la phrase telle quelle |
| `from:plombier`, `subject:devis` | dans un champ : `subject`, `body`, `from`, `to`, `folder` |
| `facture -relance`, `devis OR facture` | sans un mot ; l'un ou l'autre |

Dans l'application, « Trier par date », au-dessus des résultats, met les plus récents d'abord ; il ne
garde alors que les messages qui ont tous les mots.

Un guillemet, un champ ou un opérateur rend toute la recherche exacte
([`design-recherche-mots.md`](design-recherche-mots.md)).

**Avec ce dont on se souvient**, en ligne de commande :

```
mail search "facture de Paul l'an dernier"
mail search "ce que j'ai envoyé à Martine cet été"
mail search "billet de train 2024" --page 2
```

La réponse dit ce qui a été compris, et `~` marque un message à qui il manque quelque chose. Ce qui est
compris change l'ordre et n'écarte rien : `--as-words epoque` rend les dates à la lettre. Le nom des
fichiers joints ne se cherche pas ([`design-recherche-souvenir.md`](design-recherche-souvenir.md)).

**Par le sens**, il faut un modèle sur la machine qui tient le store. mailcore ne télécharge rien :

```
mail model install                       # dit quels fichiers prendre, où, et leur poids
mail model install --from <répertoire>   # les vérifie et les installe
```

Le service calcule ensuite les vecteurs de lui-même, en fond. `mail vectors --bert` les fait d'un coup.
La première recherche après une pause répond par les mots seuls, le temps que le modèle se charge.
`mail search` cherche par les mots seuls ; avec `--daemon`, il profite aussi du sens.

## La ligne de commande

| Commande | Ce qu'elle fait |
|---|---|
| `mail account add`, `list`, `probe`, `submission`, `forget` | les comptes |
| `mail sync` | relève une fois, tous les comptes ou `--account` |
| `mail import`, `index`, `thread` | importe un profil ; refait l'index ; refait les fils |
| `mail search`, `source`, `attach` | cherche ; montre un message brut ; liste et enregistre ses pièces |
| `mail send` | compose et envoie ; `--dry-run` montre sans envoyer, `--flush` reprend la file |
| `mail outbox` | la file d'envoi ; `--cancel`, `--retry`, `--resend`, `--accept`, `--forget` |
| `mail move` | déplace chez le serveur ; `--trash`, `--to`, `--create`, `--dry-run`, `--pending` |
| `mail contacts rebuild`, `complete`, `stats` | le carnet, tiré du courrier |
| `mail model install`, `mail vectors` | la recherche par le sens |
| `mail stats`, `mail doctor` | l'état du store ; ses incohérences |
| `mail daemon login`, `logout`, `status` | l'accès à un démon, avec `--daemon` |

`mail doctor --purge-orphans` supprime les contenus que plus rien ne désigne. La commande refuse tant
qu'un autre programme a le store ouvert.

**`mail move` ne supprime jamais.** Commencer par `--dry-run`. `--all` demande `--from`.

**Avec `--daemon`**, seules marchent les commandes que le démon fait à notre place : `daemon`, `import`,
`index`, `thread`, `sync`, `search`, `source`, `stats`, et `move` sans `--all` ni `--dry-run`. Les autres
touchent au trousseau, au modèle ou aux fichiers de la machine du démon : elles se lancent là-bas, et le
disent.

## Le démon

```
maild token                          # génère un jeton, l'affiche, n'écrit rien
MAILCORE_TOKEN=… maild http          # sert sur 127.0.0.1:7847
maild check --listen 0.0.0.0:7847    # vérifie une configuration sans rien ouvrir
```

| Option | Sens |
|---|---|
| `http --listen` | l'adresse d'écoute, `127.0.0.1:7847` par défaut |
| `http --tls-cert`, `--tls-key` | un certificat et sa clé, en PEM ; l'un sans l'autre est refusé |
| `http --insecure-no-tls` | servir en clair hors de la machine : on affirme qu'une barrière extérieure protège |
| `stdio --protocol mcp` ou `api` | sert un client sur la même machine ; `mcp` est le défaut |
| `--profile` | un profil que les clients auront le droit de faire importer ; répétable |
| `--ui-dir` | le répertoire du front web à servir |

Le démon refuse de démarrer sans jeton, et sans TLS hors de la machine sauf `--insecure-no-tls`. Les
raisons sont dans [`ARCHITECTURE.md`](ARCHITECTURE.md#transports-et-authentification).

**Depuis un autre poste**, monter un tunnel chiffré (SSH, WireGuard) jusqu'au port du démon, puis :

```
mail --daemon 127.0.0.1:7847 daemon login     # lit le jeton au clavier, le range au trousseau
mail-shell --daemon 127.0.0.1:7847
```

Les clients parlent en clair et refusent d'envoyer un jeton hors de la machine : le tunnel n'est pas une
option pour eux. Branchée ainsi, l'application ne déclare pas de compte ; cela se fait sur la machine du
démon.

**Pour l'arrêter**, `SIGTERM` ou `Ctrl-C`. Lui laisser cinq minutes : il finit l'envoi en cours. Ne pas
lancer à la fois `maild http` et l'application locale sur le même store : les deux feraient le même
travail de fond.

**En conteneur**, `Dockerfile` et `compose.yaml` sont à la racine, avec leur mode d'emploi en tête.
L'image n'a pas de trousseau. Sans service de secrets joignable, le démon sert et cherche dans une boîte
déjà remplie, mais ne peut ni relever ni envoyer.

## Le serveur MCP

Un client sur la même machine lance lui-même :

```
maild --store <chemin du store> stdio
```

Ce processus **ne fait que lire**. Il ne crée pas de store et n'en migre pas : si le store est ancien,
l'ouvrir une fois avec l'application. Il peut tourner à côté d'elle.

Un client distant passe par `maild http`, sur `/mcp`, avec un jeton. Lui donner un second jeton,
`MAILCORE_MCP_TOKEN`, qui n'ouvre que `/mcp` : le jeton du démon, lui, permet aussi d'envoyer et de
ranger.

| Outil | Ce qu'il rend |
|---|---|
| `search_mail` | les messages trouvés, sans leur corps |
| `get_message` | un message, en texte, avec le nom de ses pièces |
| `get_thread` | les messages d'un fil |
| `list_folders` | les dossiers et leurs compteurs |
| `get_contact_history` | les échanges avec une adresse |

Aucun outil n'envoie, ne déplace ni ne marque. Mais le texte rendu est écrit par des inconnus, et un
message peut s'adresser au modèle : lire [`PRIVACY.md`](PRIVACY.md), § 8 sexies, avant de donner la
boîte à un agent qui a d'autres outils.

## Variables d'environnement

| Variable | Lue par | Sens |
|---|---|---|
| `MAILCORE_STORE` | tous | la racine du store, comme `--store` |
| `MAILCORE_DAEMON` | `mail`, `mail-shell` | l'adresse d'un démon, comme `--daemon` |
| `MAILCORE_TB_PROFILE` | `mail import`, `maild` | un profil Thunderbird, comme `--profile` |
| `MAILCORE_TOKEN` | `maild` | le jeton du démon : il ouvre tout. Obligatoire pour `http`, 32 caractères au moins |
| `MAILCORE_MCP_TOKEN` | `maild` | facultatif : un second jeton, qui n'ouvre que `/mcp`. Il doit être différent |
| `MAILCORE_UI` | `maild` | le front web, comme `--ui-dir` |
| `RUST_LOG` | tous | le détail du journal. Partout, une barrière empêche les bibliothèques d'y écrire le contenu d'un message, quoi que dise la variable |

Les clients ne lisent aucun jeton dans l'environnement : ils le prennent au trousseau.

`compose.yaml` demande aussi `MAILCORE_STORE_PATH`, le répertoire de l'hôte à monter. Il transmet
`MAILCORE_MCP_TOKEN` s'il est posé dans `.env`.

Les autres variables `MAILCORE_…` du code — `MAILCORE_VECTORS_DELAY_MS`, `MAILCORE_UI_BENCH`,
`MAILCORE_UI_CAPTURE…`, `MAILCORE_TEST_…` — servent aux tests, aux mesures et aux captures. Elles n'ont
pas d'usage ordinaire.

## Quand quelque chose ne va pas

- **Le journal** : l'application écrit dans le répertoire `journal` à côté de ses autres fichiers, et
  donne son chemin dans « Paramètres », « Comptes », « En cas de problème ». Il ne contient ni sujet ni corps, mais des noms de serveurs et
  leurs réponses. Le relire avant de le joindre à un rapport.
- **`mail doctor`** cherche ce qui manque entre les messages, la base et l'index.
- **L'index et les vecteurs se refont** depuis les messages : `mail index`, puis
  `mail vectors --bert --rebuild`. Les perdre ne perd aucun courrier.
