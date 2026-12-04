# Déplacer un message côté serveur — conception

**Statut : conception du 2026-12-01, écrite dans le code le 2026-12-04** —
`mailcore::store::moves` (`SCHEMA_V18`), `mailsync::moves`, `mail move`, `messages.move` et
`moves.*`. Ce que la mise en œuvre a changé ou appris est en fin de document, « Ce que la mise en
œuvre a appris ». Les vrais comptes restent à essayer.

## Ce qui change, et ce qui ne change pas

Jusqu'ici, la seule écriture côté serveur est le drapeau `\Seen` (`docs/PHASE-2.md`, poussé
depuis la phase 3). Le besoin est de **ranger** : vider deux anciennes boîtes de fournisseur
d'accès, puis n'importe quel compte, Gmail compris. Ranger veut dire **déplacer** un message vers
un autre dossier du même compte, et « supprimer » veut dire **déplacer vers la corbeille**.

La décision nouvelle : **le serveur reçoit maintenant deux sortes d'écritures — `\Seen` et les
déplacements. Jamais une suppression définitive.** Vider la corbeille reste un geste de
l'utilisateur, hors de mailcore. La rétention de la corbeille chez le fournisseur — Gmail la purge
au bout de trente jours — borne ce « jamais » : c'est le fournisseur qui efface, pas nous.

La phase 2 refusait d'écrire parce qu'« un bug de sync qui supprime du courrier n'est pas
rattrapable ». L'argument tient toujours ; ce qui a changé est qu'un déplacement **se rattrape**
— le message est dans un autre dossier, pas parti — à une condition, qui structure toute la
conception : **aucune commande ne peut retirer d'un dossier autre chose que les UID qu'on a
désignés.**

## Le piège qui décide de tout : `EXPUNGE` et `CLOSE`

Sans `MOVE`, déplacer est `COPY`, puis `\Deleted`, puis une purge. Or la purge IMAP de base —
`EXPUNGE` — retire **tous** les messages marqués `\Deleted` du dossier, y compris ceux qu'un autre
client a marqués et qu'il comptait garder jusqu'à sa propre purge. Thunderbird tourne en parallèle
sur ces comptes. `CLOSE` fait la même purge, en silence, en refermant le dossier.

D'où trois règles :

- **`UID MOVE` (RFC 6851)** quand le serveur annonce `MOVE` : atomique côté serveur, rien à purger ;
- sinon **`UID COPY` + `UID STORE +FLAGS.SILENT (\Deleted)` + `UID EXPUNGE`** — ce dernier vient
  d'`UIDPLUS` (RFC 4315) et ne purge **que les UID nommés** ;
- ni `MOVE` ni `UIDPLUS` : **refus**, écrit sur la ligne, en français. Jamais `EXPUNGE`, jamais
  `CLOSE` — le client n'émet aujourd'hui ni l'un ni l'autre, et un contrôle négatif le verrouille.

Second piège, plus discret : **`BODY[]` sous `SELECT` pose `\Seen`.** La moisson lit sous
`EXAMINE`, où ce n'est pas le cas. Toute lecture faite pendant une poussée — la vérification après
coupure, plus bas — demande `BODY.PEEK[]`.

## Le schéma : `SCHEMA_V18`, une table d'intentions

```sql
CREATE TABLE moves (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    -- La copie à déplacer : un UID ne vaut que sous sa validité, écrite avec lui.
    folder_id     INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    uid           INTEGER NOT NULL,
    uidvalidity   INTEGER NOT NULL,
    message_id    INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    -- La cible : un dossier connu, ou un chemin à créer (`--create`), jamais les deux.
    target_id     INTEGER REFERENCES folders(id) ON DELETE CASCADE,
    target_path   TEXT,
    state         TEXT NOT NULL,     -- voir ci-dessous
    asked_at      INTEGER NOT NULL,
    tried_at      INTEGER,
    last_error    TEXT,              -- la phrase du refus, composée après la décision
    -- Le témoin de `copying` : l'état de la cible juste avant le `COPY`.
    target_validity_before INTEGER,
    target_uidnext_before  INTEGER,
    -- Ce que `COPYUID` a dit de la copie faite, en `copied`.
    copied_uid    INTEGER,
    copied_validity INTEGER,
    UNIQUE (folder_id, uid),
    CHECK ((target_id IS NULL) <> (target_path IS NULL))
);
CREATE INDEX moves_by_ref ON moves (folder_id, message_id);
```

**Une ligne par copie, pas par message** — la leçon de `flag_pushes` : le serveur connaît des UID
dans des boîtes. Un geste sur un message dans un dossier vise toutes ses copies **de ce dossier**,
et rien ailleurs ; ses autres références (l'archive Gmail, une copie identique ailleurs) ne bougent
pas.

**`AUTOINCREMENT`** pour la raison de `SCHEMA_V16` : `--cancel <n>` désigne une ligne par son
numéro, et un numéro réutilisé annulerait un autre geste.

**`message_id` est dénormalisé, sans risque** : sous une même validité, un UID désigne toujours le
même contenu. Il sert l'affichage (masquer la référence) et le report après renumérotation.

### Les états

| état | ce qui est sûr | qui peut y toucher |
|---|---|---|
| `pending` | rien n'est parti | geste (recible, annule), poussée (prend) |
| `moving` | `UID MOVE` peut-être parti | poussée seule |
| `copying` | `UID COPY` peut-être parti | poussée seule |
| `copied` | une copie existe dans la cible (`copied_uid`) ; la source reste à purger | poussée seule |
| `refused` | le serveur, ou une règle, a refusé **avant toute écriture** ; rien n'a bougé | geste (recible, annule, `--retry`) |

**`refused` ne s'atteint qu'avant la première écriture chez le serveur.** Un `NO` sur `UID MOVE`
ou `UID COPY` n'a rien laissé — `MOVE` est atomique, et la RFC 3501 §6.4.7 oblige un `COPY` refusé
à remettre la cible dans son état d'avant. Un `NO` sur `UID STORE \Deleted` ou `UID EXPUNGE`, lui,
arrive **après** la copie — une boîte où l'on peut lire mais pas supprimer : la ligne reste
`copied`, avec son `last_error`, et chaque passage reprend à la purge, jamais au `COPY`. Sans cette
règle, `--retry` ferait `refused` → `pending` → un second `COPY`, le doublon que tout le reste
existe pour empêcher. Une telle ligne masque le message dans la source — sa copie y est marquée
`\Deleted`, et la cible l'a — et `mail move --pending` dit « copié, purge refusée » avec la phrase
du serveur.

Une ligne réussie **disparaît**, dans la transaction qui oublie la copie source : il n'y a pas
d'état `done`, comme `flag_pushes` n'a pas de ligne « poussée ».

Chaque transition vers `moving` ou `copying` est **écrite et validée avant la commande** qu'elle
décrit — la règle de la file d'envoi. Le sens de l'erreur est le même : une coupure peut laisser un
faux « peut-être parti », jamais un faux « rien n'est parti ». Mais à la différence de SMTP, **IMAP
permet de demander** : un état incertain se tranche en interrogeant le serveur, pas l'utilisateur.

## Le geste : `Store::request_moves`

Une fonction, appelée par la CLI et par l'API, dans **une transaction** :

1. trouve les copies `(folder, uid)` du message dans le dossier source, dans `remote_uids` ;
2. **refuse**, avec une phrase, ce qui ne se déplace pas :
   - un message sans copie côté serveur — un import mbox n'est jamais « déplacé » ;
   - un dossier jamais synchronisé (pas d'`UIDVALIDITY`) ;
   - une cible dans un autre compte, ou égale à la source ;
   - une ligne déjà en `moving`, `copying` ou `copied` : « déplacement en cours » ;
3. écrit ou **remplace** la ligne : `INSERT … ON CONFLICT (folder_id, uid) DO UPDATE … WHERE
   moves.state IN ('pending', 'refused')`. Le dernier geste remplace le précédent, comme pour
   `\Seen` ; le refus d'une ligne prise est **dans le `WHERE`**, pas dans un `if` après lecture.

`--dry-run` appelle la même fonction de planification, sans l'étape 3 : la liste affichée est
celle que l'écriture aurait produite, pas une seconde lecture qui pourrait en différer.

**La corbeille** est le dossier du compte de rôle `trash` — l'attribut `SPECIAL-USE \Trash` quand le
serveur l'annonce, le nom sinon (`FolderKind::guess` reconnaît `Trash` et `Corbeille`). Aucun :
refus, « nommez la corbeille avec `--to` ». **Plusieurs : refus aussi** — choisir à la place de
l'utilisateur où va son courrier est exactement ce qu'un rôle deviné ne doit pas faire. Pas de
colonne de configuration de corbeille par compte : `--to` suffit au cas ambigu.

## Ce que la liste montre entre le geste et la poussée

**Le message quitte la liste source tout de suite, et n'entre dans la cible qu'une fois le serveur
d'accord.**

Deux façons écartées, et pourquoi :

- **retirer la référence ou la copie à l'avance.** La moisson ne redemande jamais un UID connu : une
  poussée refusée laisserait masqué pour toujours un message que le serveur a encore ;
- **une marque dans `refs.flags` ou `remote_uids.flags`.** Toutes deux sont réécrites par la
  relecture et par `refresh_ref_flags` — la leçon de `\Seen`.

Retenu : **une vue**, seule définition de « visible », que lisent la liste et les compteurs :

```sql
CREATE VIEW shown_refs AS
SELECT r.* FROM refs r
 WHERE NOT EXISTS (SELECT 1 FROM moves m
                    WHERE m.folder_id = r.folder_id AND m.message_id = r.message_id
                      AND m.state <> 'refused');
```

`refs` reste dérivée du serveur, sans exception ; annuler ou refuser **fait réapparaître** le
message sans rien reconstruire. Une ligne `refused` ne masque pas : le message est là, et la
raison se lit dans `mail move --pending`.

**Le coût est sur la requête du critère 2**, et il se mesure, il ne s'estime pas :

- `Store::page` : une sonde d'index `moves_by_ref` par ligne rendue, cent au plus ; un test vérifie
  par `EXPLAIN QUERY PLAN` que SQLite aplatit la vue et sert encore la page par `refs_folder_date` ;
- `folder_counts` parcourt toutes les références : il **soustrait** le décompte des lignes en
  attente plutôt que de sonder cent mille fois une table presque toujours vide — compté en
  **couples `(dossier, message)` distincts**, puisqu'un message à deux copies a deux lignes et une
  seule référence ;
- remesurer le défilement du critère 2 de la phase 1 avec une table vide **et** avec dix mille
  lignes en attente, au repos, trois exécutions dont on jette la première. Si la page régresse, le
  repli est une colonne `refs.leaving` — écartée d'abord parce qu'elle ferait **deux vérités** à
  tenir d'accord, ce qui finit toujours par ne plus l'être.

Restent hors de la vue, assumés : la recherche (un message en partance reste trouvable, il existe),
et le champ « dossier » de l'index plein texte, qui ne suit déjà pas les déplacements faits par un
autre client — défaut antérieur, à traiter à part.

## La poussée : `mailsync::moves::push_moves`

### Où elle tourne

Dans `sync_account_over`, **après** `discover` et `enable`, **avant** `statuses` :

```
discover → enable → [pour chaque dossier avec des lignes : push_seen, puis push_moves] → statuses → boucle
```

- **avant `statuses`**, parce que l'instantané `LIST-STATUS` doit voir le résultat : la source a
  perdu des messages, la cible en a gagné, et toutes deux sont relues dans le même passage. Une
  poussée faite dans la boucle laisserait une cible déjà sautée attendre le passage suivant ;
- **`push_seen` d'abord**, pour que le drapeau voyage avec le message : un `\Seen` en attente sur
  une copie déplacée ensuite tomberait sur un UID disparu ;
- `harvest_watched` appelle aussi `push_moves` après `push_seen`, pour l'appel isolé ; il n'y
  trouve rien quand le pré-passage a tourné. Une seule fonction, deux appelants ;
- `up_to_date` gagne le refus de tête : une ligne `pending`, `moving`, `copying` ou `copied` est,
  avec `\Seen`, une raison locale de ne pas sauter le dossier. C'est le point que `CLAUDE.md`
  désigne pour tout nouvel état poussable.

Côté démon, rien de nouveau : c'est le job `Kind::Sync`. La règle 3 tient — le geste écrit une
ligne et rend la main.

### Un seul pousseur par store

La coquille, le démon et `mail move` peuvent ouvrir le même store. Deux `UID COPY` du même message
feraient deux copies. La poussée prend donc un **verrou de fichier du store** (`moves.lock`, la
forme de `Store::lock_delivery`), **sans attendre** : déjà pris, le pré-passage est sauté — l'autre
pousseur est en train de faire le travail — et les lignes restent pour le passage suivant. Sous le
verrou, une ligne se **prend** par un `UPDATE … WHERE state = <état relu> AND target_id IS <cible
relue> AND target_path IS <chemin relu>` (la forme de `claim_outgoing`) : l'état seul ne suffit pas,
une ligne **reciblée** reste `pending` et partirait vers l'ancienne cible. Le lot est ensuite
**relu après la prise** ; une fois prise, une ligne refuse tout geste, donc cette lecture est
stable.

### L'algorithme, par dossier source

Le travail se groupe par `(source, cible)` en ensembles d'UID, par lots bornés comme ceux de la
moisson.

0. **Les refus qui ne demandent aucune commande, d'abord** : ni `MOVE` ni `UIDPLUS` dans les
   capacités relues après authentification, ou la règle Gmail ci-dessous. Une ligne `pending` est
   alors `refused` **avant** le `SELECT` et avant tout `CREATE` — sinon un dossier serait créé chez
   le serveur sur une ligne qui dit « rien n'a été touché ». Une ligne déjà `copied` n'est pas
   concernée : elle reprend à la purge, qui demande `UIDPLUS` et qu'elle a eu.
1. **`SELECT` de la source** — le droit d'écrire, au dernier moment, pour ce dossier seulement.
2. **Validité** : l'`UIDVALIDITY` rendue doit être celle de la ligne **et** celle du store. Sinon,
   rien ne part (voir plus bas).
3. **Présence** : `UID FETCH <ensemble> (UID)`. Un UID absent est **déjà parti** — déplacé par nous
   avant une coupure, ou par un autre client. Dans les deux cas la source ne l'a plus : la ligne se
   termine en oubliant la copie, sans commande. C'est ce qui rend toute reprise idempotente sans
   dépendre de la façon dont un serveur répond à un `UID MOVE` sur un ensemble vide.
4. **La cible existe**, seulement s'il reste quelque chose à déplacer : elle a un `remote_name`.
   Pour un `target_path` (`--create`) : `CREATE`, avec
   le chemin converti au séparateur que le `LIST` du passage annonce et encodé en UTF-7 modifié ;
   un « existe déjà » (`[ALREADYEXISTS]`, ou un `NO` suivi d'un `LIST` qui la montre) vaut succès ;
   puis `upsert_folder`, `set_remote_name`, et les lignes pointent le dossier. Sans `--create`, un
   `[TRYCREATE]` du serveur est un refus : « le dossier n'existe pas sur le serveur ; relancez avec
   `--create` ».
5. **Selon les capacités**, relues après authentification :
   - **`MOVE`** : ligne → `moving` (validée), puis `UID MOVE <ensemble> <cible>`. Le `COPYUID` arrive
     en réponse non étiquetée quand le serveur a aussi `UIDPLUS` ;
   - **`UIDPLUS` sans `MOVE`** : témoin d'abord — `STATUS <cible> (UIDNEXT UIDVALIDITY)`, écrit avec
     l'état `copying` et validé —, puis `UID COPY`. Le `COPYUID` de la réponse étiquetée passe la
     ligne en `copied` (validé). Puis `UID STORE <ensemble> +FLAGS.SILENT (\Deleted)` et
     `UID EXPUNGE <ensemble>`, sur **nos** UID seulement ;
   - **ni l'un ni l'autre** : déjà `refused` à l'étape 0, avec « le serveur n'annonce ni MOVE ni
     UIDPLUS : déplacer demanderait une purge qui emporterait aussi les messages qu'un autre client
     a marqués supprimés. Rien n'a été touché. »
6. **Le store**, dans une transaction : `forget_copy` de chaque copie source (la référence part
   avec la dernière), suppression des lignes **telles qu'elles ont été prises** — état et cible
   compris, comme `forget_pending_seen` n'oublie que le sens poussé —, et, si un `COPYUID` est
   connu **et** que la validité qu'il annonce est celle que le store a de la cible :
   `record_copy` dans la cible avec les drapeaux de la copie source, `insert_ref`,
   `refresh_ref_flags`. Sans ça, vider un dossier de dix mille messages vers la corbeille
   retéléchargerait les dix mille corps à la moisson suivante de la corbeille — la dédup
   n'écrirait aucun blob, mais la bande passante serait repayée. Sans `COPYUID`, ou sous une autre
   validité, la moisson de la cible les trouve, comme n'importe quelle arrivée.

Un refus du serveur sur un lot se range sur ses lignes (`last_error`, `tried_at` ; `refused`
seulement avant la première écriture, voir les états) et n'interrompt ni les autres lots ni la
moisson — la règle de `push_seen`. Une erreur réseau
interrompt le passage ; les lignes restent dans leur état, et c'est ce que la section suivante
couvre.

Le refus de Gmail en plus (capacité `X-GM-EXT-1`) est décrit plus bas.

## Les fenêtres de coupure, et pourquoi chacune est sûre

La propriété : **après n'importe quelle coupure suivie d'une reprise, le message est dans la cible
au moins une fois, la source ne l'a plus, et la cible ne l'a pas deux fois de notre fait.**

| coupure | état laissé | la reprise |
|---|---|---|
| avant toute commande | `pending` | pousse normalement |
| `moving` validé, `UID MOVE` pas parti ou pas répondu | `moving` | présence (étape 3) : absent → fini ; présent → `MOVE` n'a pas eu lieu (il est atomique), on le refait |
| `MOVE` fait, store pas écrit | `moving` | absent → fini ; la cible trouve la copie à sa moisson |
| `copying` validé, `UID COPY` exécuté, réponse perdue | `copying` | **on ne recopie pas avant d'avoir demandé** : sous la validité du témoin, `UID FETCH <uidnext_before>:* (UID RFC822.SIZE)` dans la cible, puis `BODY.PEEK[]` des seules tailles égales, hachées et comparées au `blob_hash` du message. Trouvé → `copied` ; absent → `COPY` refait. Validité de la cible changée : même recherche sur tout le dossier |
| `copied`, avant `\Deleted` ou avant `UID EXPUNGE` | `copied` | pas de `COPY` ; `STORE +FLAGS (\Deleted)` et `UID EXPUNGE` refaits — tous deux idempotents |
| `UID EXPUNGE` fait, store pas écrit | `copied` | présence : absent → fini |

La vérification par contenu ne demande pas que la copie trouvée soit **la nôtre** : la propriété
est « au moins une copie dans la cible », et une copie identique déjà présente la satisfait. C'est
l'adressage par contenu appliqué à la reprise.

Pendant la fenêtre `copied`, la source porte des messages `\Deleted` : Thunderbird peut les
afficher barrés, ou les purger lui-même. Les deux sont sans dommage — une copie existe déjà dans la
cible.

## `UIDVALIDITY`

**Une ligne ne part que sous sa validité**, comparée à celle que le `SELECT` rend **avant** toute
commande d'écriture — l'ordre corrigé le 2026-10-19 pour `\Seen`, d'emblée ici. Si elle a changé :
aucune commande, et la moisson du dossier qui suit voit la renumérotation.

Elle fait alors pour les déplacements ce qu'elle fait pour les marques : **avant**
`forget_folder`, elle relit les lignes **par message** (`pending_moves_by_message`, jointure sur
`remote_uids` qui porte encore l'ancienne numérotation) ; `forget_copies` efface les lignes avec
les copies, dans la même transaction ; après la moisson, les gestes sont **reposés par
`request_moves`** sur les nouveaux UID et la nouvelle validité, en gardant état et colonnes de
témoin — une ligne `copied` reste `copied`, son `copied_uid` désigne une copie de la **cible**, que
la renumérotation de la source n'a pas touchée. Un message qui n'est pas revenu dans la source perd
son geste, journalisé : il n'y a plus rien à déplacer. Le message qui a hérité de l'ancien UID n'est
jamais touché — c'est le test.

`forget_copy` (un UID disparu à la moisson) retire aussi la ligne de cette copie : la source ne l'a
plus, le geste est sans objet.

## Gmail

**Ce qui suit est la documentation de Gmail, pas une mesure** : à vérifier sur un vrai compte,
un message d'essai, avant d'y vider quoi que ce soit.

Un dossier Gmail est une **étiquette**, et déplacer change des étiquettes. Gmail annonce `MOVE` ;
c'est le chemin pris, jamais le repli — sa purge suit un réglage du compte (« archiver »,
« corbeille », « supprimer définitivement ») qu'on ne lit pas.

Ce qui est pris en charge :

- **n'importe quel dossier → la corbeille** (`\Trash`, « [Gmail]/Corbeille » chez un compte en
  français) : Gmail retire le message de toutes ses étiquettes et de « Tous les messages » ;
- **la boîte de réception ↔ une étiquette ordinaire** : l'étiquette change, le message reste dans
  « Tous les messages ».

Ce qui est **refusé à la poussée**, sur un serveur qui annonce `X-GM-EXT-1` et d'après les
attributs du `LIST` du passage : une source `\All` vers autre chose que `\Trash` (sortir de « Tous
les messages » n'a pas de sens défini), et une cible `\All`, `\Flagged` ou `\Important` (des vues,
pas des rangements). La phrase le dit et renvoie ici.

Conséquence visible : le message déplacé de la boîte de réception vers la corbeille disparaît
aussi de la référence « Tous les messages » — à la moisson suivante de ce dossier, pas au geste.

## La surface

### CLI : `mail move`

```
mail move --account <n> [--from <dossier>] (--to <dossier> [--create] | --trash) [--dry-run] <id>...
mail move --account <n> --from <dossier> --all (--to <dossier> [--create] | --trash) [--dry-run]
mail move --pending                 # les lignes, leur état, leur refus
mail move --cancel <n>              # pending ou refused seulement, refus dans le WHERE
mail move --retry <n>               # refused → pending
```

- les `<id>` sont ceux que `mail search` affiche, donc des **contenus** : `--from` est exigé
  quand le message a des références dans plusieurs dossiers du compte ;
- `--dry-run` liste exactement ce qui partirait : dossier source, UID, date, expéditeur, sujet,
  cible (« à créer » le cas échéant), et les refus avec leur raison. Il n'ouvre aucune connexion
  et n'écrit rien — vérifié sur la base **et** sur le `-wal` ;
- sans `--dry-run`, en local : les lignes, puis un passage de synchronisation du compte, qui
  pousse puis relit — comme `mail send` remet lui-même. Avec `--daemon` : la méthode d'API, puis
  le suivi du job.

### API du démon

- `messages.move` `{folder, ids, to | trash, create}` → `{staged, refused, job}` : écrit par
  `request_moves`, puis met un `Sync` du compte en file **sauf si un job en file le couvre** — la
  règle de `watch::covered`, un job en cours ne couvre pas ce qui arrive pendant qu'il tourne ;
- `moves.list`, `moves.cancel`, `moves.retry`.

**Pas d'outil MCP.** Un modèle qui parcourt une boîte pourrait mettre du courrier à la corbeille ;
le même raisonnement qui sépare `messages.mark_read` de `messages.get`. Un test vérifie que la liste
des outils MCP ne le porte pas.

### Coquille

Plus tard. Le geste passera par `request_moves`, la liste lit déjà la vue, et un refus devra
s'afficher sur le message réapparu.

## `mailfake` : ce qu'il faut lui ajouter d'abord

Il ne peut pas servir ces tests aujourd'hui.

- **un journal des commandes reçues** (`Server::commands()`), arguments de `LOGIN` et
  `AUTHENTICATE` masqués, et un instantané des boîtes (`Server::mailbox(nom)`) pour regarder le
  résultat **chez le serveur** plutôt que de le déduire d'une seconde moisson ;
- `UIDPLUS` est annoncé en dur : il devient configurable, avec `MOVE` ;
- `UID MOVE` (avec `COPYUID` et `EXPUNGE` non étiquetés), `UID COPY` (`COPYUID`, `[TRYCREATE]`),
  `UID EXPUNGE`, `CREATE` (`[ALREADYEXISTS]`), `STATUS` ;
- `EXPUNGE` et `CLOSE` **vraiment implémentés** — ils purgent tout `\Deleted` —, sinon le test du
  message d'un autre client ne peut pas tomber ;
- `SELECT` répond `[READ-ONLY]` même en écriture : `[READ-WRITE]` ;
- `uidnext()` se calcule sur les messages présents : il **recule** quand le dernier est purgé, et
  une copie reprendrait un UID déjà donné. Il compte aussi les purgés ;
- une panne `CutAfterExecuting { commande }`, **à un coup** : la commande est appliquée à l'état,
  la connexion coupée avant la réponse étiquetée. `ClosesAfter` est un budget d'octets et ne sait
  pas viser ce moment.

## Plan de tests

Contre `mailfake`, stores jetables (`tempfile`) ; jamais `measurements/` ni le store de production.
Chaque test lit le journal du faux serveur.

1. **serveur `MOVE`** : le message est dans la cible chez le serveur, plus dans la source ; la
   référence source part, la cible est enregistrée par `COPYUID` **sans** `BODY[]` à la moisson
   suivante ; la ligne a disparu ;
2. **serveur `COPY` + `UIDPLUS`** : `UID COPY`, `UID STORE … +FLAGS.SILENT (\Deleted)`,
   `UID EXPUNGE <nos UID>`, dans cet ordre ;
3. **ni `MOVE` ni `UIDPLUS`** : `refused`, la phrase, aucune commande d'écriture au journal, le
   message réapparaît dans la liste ;
4. **`UIDVALIDITY` changée entre le geste et la poussée** : aucune écriture ; après la moisson la
   ligne est reposée sur le nouvel UID du **même** message ; le passage suivant le déplace, et le
   message qui a hérité de l'ancien UID est intact chez le serveur ;
5. **coupure après `UID COPY` exécuté, réponse perdue** : la reprise n'émet pas de second `COPY` ;
   une seule copie dans la cible ; la source purgée ;
6. **coupure entre `\Deleted` et `UID EXPUNGE`** : la reprise n'émet aucun `COPY` ; et un `NO`
   sur `UID EXPUNGE` laisse la ligne `copied`, jamais `refused` — `--retry` y est refusé ;
7. **coupure après `UID MOVE` exécuté** : la reprise n'émet pas de second `MOVE` ;
8. **contrôle négatif** : un utilitaire, appelé par chaque test, vérifie qu'aucun `EXPUNGE` nu ni
   `CLOSE` n'est au journal ; **et son contrôle inverse** — un `EXPUNGE` envoyé à la main est vu
   par l'utilitaire **et** purge le message de l'autre client, preuve que le test peut tomber ;
9. **un message `\Deleted` par un autre client survit**, sur le chemin `MOVE` comme sur le repli ;
10. **un geste pendant la poussée** : sur la ligne prise, refusé avec sa phrase ; sur un autre
    message, gardé et poussé au passage suivant — la poussée n'oublie que ce qu'elle a pris ;
11. le dernier geste remplace le précédent, une seule ligne ; `--cancel` refusé sur `moving` ; une
    ligne reciblée entre la lecture et la prise n'est pas prise — le message part vers la nouvelle
    cible, au passage suivant ;
11 bis. **l'intention survit à un redémarrage** : store fermé puis rouvert entre le geste et la
    poussée, pour une ligne `pending` et pour une ligne `copied` — la seconde reprend à la purge ;
11 ter. sans `MOVE` ni `UIDPLUS`, avec `--create` : **aucun `CREATE`** au journal ;
12. **deux pousseurs** : le second saute, un seul `COPY` au journal ;
13. un dossier avec une ligne en attente n'est **jamais** sauté par `LIST-STATUS` ;
14. `\Seen` en attente puis déplacement : la copie dans la cible est lue chez le serveur ;
15. `--create` : un `CREATE`, toléré s'il existe déjà ; sans `--create`, `[TRYCREATE]` → refus qui
    nomme `--create` ; encodeur UTF-7 modifié : aller-retour avec `decode`, accents, `&`, noms
    malformés ; séparateur `.` ;
16. **la vérification de reprise lit en `BODY.PEEK[]`** : la copie de la cible n'est pas marquée lue ;
17. serveur `X-GM-EXT-1` : `\All` → étiquette refusé, `\All` → `\Trash` accepté ;
18. refus au geste : message sans copie (import mbox), plusieurs dossiers sans `--from`, deux
    corbeilles, source égale à la cible ;
19. la liste : `page` et `folder_counts` masquent une ligne en attente, pas une `refused` ; un
    message à **deux copies** dans le dossier n'est soustrait qu'une fois ; `EXPLAIN QUERY PLAN` de
    la page sert encore `refs_folder_date` ;
20. migration : un store en v17 fabriqué par `migrations::apply_up_to` passe en v18 ;
21. `--dry-run` n'écrit rien, base et `-wal`, et rend la même liste que l'écriture ;
22. `messages.move` met un `Sync` en file sauf si un job **en file** le couvre ; pas d'outil MCP ;
23. journal : aucun nom de dossier ni sujet dans un `tracing` — des numéros (`docs/PRIVACY.md` §8) ;
24. `mailfake` : `UIDNEXT` ne recule pas après la purge du dernier UID.

Puis, sur les vrais comptes et seulement là : `mail account probe` pour lire ce que les deux
serveurs annoncent, un `--dry-run`, un déplacement d'un message vers un dossier créé pour l'essai,
sa vérification dans Thunderbird, et le retour. Les mesures écrites dans `docs/` sont
pseudonymisées.

## Ce qui reste dehors

- la **suppression définitive**, sous toutes ses formes : `EXPUNGE`, `CLOSE`, `DELETE` d'un
  dossier, vider la corbeille ;
- le déplacement **entre deux comptes** (`APPEND` puis purge : deux serveurs, aucune atomicité) ;
- déplacer un message **sans copie serveur** (import mbox) — le store n'a rien à pousser ;
- les règles de tri automatique ;
- renommer ou supprimer un dossier ;
- l'interface de la coquille, et l'affichage d'un refus sur le message réapparu ;
- le suivi des déplacements par le champ « dossier » de l'index plein texte.

## Ce qu'il faudra réécrire en même temps que le code

La décision de la phase 2 est écrite à plusieurs endroits, qui mentiraient :

- `CLAUDE.md`, « Décisions déjà prises », la ligne de la phase 2 ;
- `docs/ARCHITECTURE.md` (les écritures côté serveur) et `docs/PRIVACY.md` (ce que le fournisseur
  apprend : rien qu'il n'héberge déjà ; les noms de dossiers créés sont écrits par l'utilisateur et
  ne vont pas au journal) ; une note de renvoi dans `docs/PHASE-2.md` ;
- l'en-tête de `mailsync` (« il ne supprime rien, ne déplace rien, ne crée aucune boîte »), la
  documentation de `Client::examine`, `Client::select` et `push_seen` (« rien n'écrit côté serveur
  sauf `\Seen` ») ;
- `SCHEMA_V6` et `SCHEMA_V15` (« pourquoi seulement `\Seen` ») — un ajout, pas une réécriture :
  une migration ancienne dit ce qui était vrai à sa date ;
- l'en-tête de `mailfake` et la documentation de `uid_store` ;
- `mail doctor`, qui compte les poussées en attente, compte aussi les déplacements.

## Questions tranchées par un défaut

1. **Le message quitte la liste source au geste**, par une vue ; il n'entre dans la cible qu'après
   le serveur. Repli mesuré si la page régresse : une colonne sur `refs`.
2. **Corbeille ambiguë ou absente : refus**, pas de réglage par compte ; `--to` tranche.
3. **Pas d'outil MCP** pour déplacer.
4. **Un geste sur une ligne en cours est refusé**, pas mis en attente derrière elle.
5. **Le verrou de poussée ne s'attend pas** : un pousseur occupé fait sauter le pré-passage.
6. **`mail move` local pousse lui-même**, par un passage de synchronisation du compte.
7. **`--all` existe**, mais seulement avec un `--from` explicite.
8. **Gmail** : corbeille et boîte de réception ↔ étiquette ; le reste refusé à la poussée.

Ouvertes, et qui ne se tranchent pas d'ici :

- **ce que les deux anciens serveurs annoncent** — `MOVE`, `UIDPLUS`, `SPECIAL-USE`, l'espace de
  noms où `CREATE` doit écrire. `mail account probe` le dira ; sans `UIDPLUS` ni `MOVE`, la fonction
  refusera sur ces comptes, et c'est voulu ;
- **le comportement réel de Gmail** décrit plus haut — corbeille, étiquettes, « Tous les
  messages » — à vérifier sur un message d'essai.

## Ce que la mise en œuvre a appris — 2026-12-04

- **`MOVE` est atomique par message, pas par lot.** La RFC 6851 §3.3 permet à un `MOVE` d'échouer
  au milieu de son ensemble, chaque message déplacé **ou** intact, même sous un `NO`. Le tableau
  des coupures plus haut s'appuie sur « il est atomique » : c'est vrai d'un message, pas d'un
  ensemble. Après un `NO` à `UID MOVE`, la présence est donc redemandée ; un UID parti se termine,
  seuls les présents sont `refused`. `COPY`, lui, est atomique : la RFC 3501 §6.4.7 oblige un
  `COPY` refusé à rendre la cible dans son état d'avant.
- **`refused` s'atteint aussi depuis `moving` ou `copying`**, sur un `NO` à la commande même de la
  ligne : elle n'a rien écrit. Jamais depuis `copied`, et la clause est dans le `WHERE` de
  `Store::refuse_moves`, pas dans un `if`.
- **Un refus à une lecture du pré-passage ne fait pas échouer le compte.** Un `NO` à l'`UID FETCH`
  de présence, ou à l'`EXAMINE` d'une cible pendant une reprise, remontait jusqu'à
  `sync_account_over` : une ligne `copying` — qui ne s'annule pas — bloquait alors la
  synchronisation de tout le compte, à chaque passage, jusqu'à ce que le serveur change d'avis. La
  phrase va maintenant sur les lignes du dossier, qui attendent dans leur état, et la moisson
  continue.
- **Gmail sans `MOVE` est refusé à l'étape 0.** « Jamais le repli » était écrit comme une
  observation ; c'est une règle, et elle a son test.
- **La reposée après renumérotation passe par `reattach_moves`**, pas par `request_moves` : elle
  garde état et témoin, et `request_moves` est la porte d'un **geste** — elle refuse, à juste
  titre, une ligne prise.
- **`harvest_watched` n'appelle pas la poussée.** Elle n'a pas le `LIST` du passage, dont la
  poussée a besoin pour ses cibles et pour la règle Gmail, et aucun appelant de production ne
  l'appelle seule : le pré-passage de `sync_account_over` est l'unique appelant.
- **Les deux barrières de validité sont redondantes, et c'est voulu.** La validité du store et
  celle de chaque ligne sont comparées au `SELECT`. Les contrôles négatifs le montrent : retirer
  l'une **ou** l'autre ne fait tomber aucun test ; retirer les deux fait tomber
  `a_renumbered_source_sends_nothing_and_the_intent_follows_its_message`.
- **Un passage coupé pendant la moisson d'un dossier renuméroté** perd les gestes des messages
  pas encore relus : `forget_copies` a effacé leurs lignes, et la reposée vient après la moisson.
  Le message réapparaît dans la source, et le journal le compte ; refaire le geste suffit.
- **`--all` et `--dry-run` ne passent pas par le démon.** `--dry-run` lit le store sans l'écrire,
  ce qui n'a de sens que là où est le store ; `--all` demanderait au démon de lister un dossier
  entier pour un client. `messages.move` prend le compte, et `create` y est un chemin plutôt
  qu'un drapeau.

Ce qui reste ouvert :

- **la reprise d'un `copying` filtre par `RFC822.SIZE`** avant de hacher. Un serveur dont la
  taille annoncée n'est pas la longueur que rend `BODY.PEEK[]` ne trouverait jamais la copie
  perdue, et la referait : un doublon dans la cible, pas une perte. À vérifier sur les vrais
  serveurs ;
- **un `MOVE` partiel chez un serveur non conforme** : la RFC 6851 §3.3 dit qu'un message ne
  *devrait* pas rester dans les deux boîtes après un échec partiel — un *SHOULD NOT*. Un serveur
  qui l'y laisserait garderait l'UID dans la source, la ligne serait `refused`, et la relancer
  ferait un second exemplaire dans la cible : un doublon, pas une perte ;
- **une ligne prise dont la cible a disparu** attend, masquée de la liste : elle ne s'annule pas
  (elle est prise) et ne se refuse pas (sa commande a peut-être porté). Il lui faudra une sortie ;
- **Linux** n'est vérifié que par la CI.
