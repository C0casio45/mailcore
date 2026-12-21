# Les filtres — conception

**Statut : conception du 2026-12-10, écrite avant le code ; le code a suivi le même jour
(`SCHEMA_V20`, `mailcore::filters`, `store::filters`).** Un filtre range le courrier qui arrive :
une règle écrite par l'utilisateur, et un déplacement chez le serveur quand elle correspond.
Le déplacement lui-même est celui de `docs/design-deplacement.md`, inchangé : ce document ne dit
que **quand** un filtre en demande un, et **ce qu'il ne doit jamais faire**.

## Le besoin, et ce qui a été décidé avec l'utilisateur

« Des filtres, comme dans Thunderbird, pour déplacer des mails dans certains dossiers. » Décidé :

- **appliqués par `maild`**, donc là où il tourne — sur un serveur, le courrier se range PC
  éteint ;
- **déplacer, et rien d'autre.** Ni supprimer, ni marquer, ni transférer. Un filtre qui
  transférerait enverrait du courrier à quelqu'un sur la foi d'un en-tête que l'expéditeur écrit ;
- **seulement ce qui arrive.** Le courrier déjà là ne bouge que sur un geste : « Appliquer à la
  boîte de réception », avec le nombre de messages concernés **avant** de confirmer ;
- **pas d'import des filtres Thunderbird.** Thunderbird continue de les appliquer de son côté :
  un filtre recréé ici tournerait deux fois, et le premier qui déplace gagne. Sans dommage — le
  second trouve la source vide, ce que la poussée tient déjà pour fait —, mais deux règles
  contradictoires rangeraient au hasard.

Ce que les filtres Thunderbird réels de l'utilisateur emploient — seul le genre de condition a
été relevé, jamais une valeur : l'expéditeur **est** une adresse, l'expéditeur **finit par** un
domaine, les destinataires (`To` ou `Cc`) **contiennent** un texte, en « toutes » ou « l'une ».
C'est le minimum ; le sujet s'y ajoute parce qu'il est déjà dans le store.

## La règle 5, et pourquoi un filtre ne la viole pas

La règle 5 interdit toute requête réseau **déclenchée par le contenu d'un mail** sans clic. Un
filtre est exactement une écriture chez le serveur décidée par le contenu d'un mail reçu, sans
clic. La réconciliation, à écrire dans `docs/PRIVACY.md` avant le code :

- **la règle 5 protège de l'expéditeur.** Une image distante, un accusé de lecture disent à
  quelqu'un d'autre que le message a été ouvert, quand et d'où. Un filtre ne parle qu'au
  **fournisseur de l'utilisateur**, qui héberge déjà le message et voit déjà chaque connexion
  IMAP : il apprend qu'un message a été rangé, ce que Thunderbird lui dit aussi. Rien ne part
  vers l'expéditeur, ni vers aucune adresse que le message contient ;
- **le geste existe, il est simplement antérieur** : écrire le filtre. C'est une instruction
  permanente, révocable, visible dans un écran ;
- **un expéditeur peut orienter le rangement.** Un `From` se falsifie : quelqu'un qui connaît un
  filtre « de patron@ → Important » peut y faire ranger son message, ou faire sortir le sien de
  la boîte de réception en imitant une lettre d'information. C'est vrai de tout client de
  courrier qui filtre, et c'est la raison de la règle précédente : un filtre ne fait **que**
  ranger, ce qui se rattrape, jamais supprimer ni répondre.

Le §8 quater de `docs/PRIVACY.md` dit aujourd'hui « un déplacement est toujours un geste de
l'utilisateur, un clic ou une commande ». La version 20 le corrige : *ou une règle qu'il a
écrite*.

## Ce qu'est une arrivée

C'est la question qui décide de tout, et la réponse évidente — « un message nouveau dans le
store » — est fausse sur Gmail. Chaque arrivée y a **deux** copies, `INBOX` et « Tous les
messages », moissonnées l'une après l'autre. Un message qui arrive entre les deux est vu d'abord
dans « Tous les messages » ; marqué « filtré » à ce moment-là, faute de copie dans la boîte de
réception, il y resterait pour toujours, en silence. Or la plupart des filtres réels de
l'utilisateur sont sur des comptes Gmail.

Ce qui est retenu, deux faits rangés et aucun de déduit :

- **un repère par boîte de réception** : `folders.filter_mark`, le plus grand UID déjà examiné,
  avec la validité sous laquelle il l'a été (`folders.filter_validity`). Les candidats d'une passe
  sont les copies de la boîte de réception **au-dessus du repère** : une requête sur la clé
  primaire de `remote_uids`. Un message qui n'est jamais dans une boîte de réception n'est jamais
  candidat, donc ne coûte rien à aucune passe ;
- **un drapeau par message** : `messages.filtered`, posé quand le message a été examiné **dans une
  boîte de réception**, et seulement là. C'est lui qui dit la vérité ; le repère ne fait que
  choisir les candidats.

Ce que chacun des deux couvre :

| Cas | Ce qui se passe |
|---|---|
| Arrivée ordinaire | UID au-dessus du repère, drapeau à 0 : examiné, puis marqué |
| Gmail, « Tous les messages » vu avant `INBOX` | rien n'est marqué au premier passage ; au suivant, la copie `INBOX` est au-dessus du repère : examinée |
| Message remis dans la boîte de réception par l'utilisateur, après un filtre | nouvel UID, au-dessus du repère — mais drapeau à 1 : **jamais redéplacé** |
| Message ramené dans la boîte de réception par un geste dans mailcore, depuis un autre dossier | le geste pose le drapeau (`store::moves::stage`, cible de type `inbox`, hors filtre) : **jamais rangé ailleurs** |
| Le même geste fait dans Thunderbird, pour un message arrivé ailleurs après la version 20 | rien ne le distingue d'une arrivée : il est examiné, et un filtre qui correspond le range — une fois, puisqu'il est marqué ensuite. Le prix de Gmail : marquer tout message vu d'abord dans un autre dossier ferait manquer, sans bruit, chaque arrivée qu'un libellé de Gmail montre avant `INBOX` |
| Renumérotation de la boîte de réception | validité différente : toutes les copies sont candidates, et le drapeau écarte tout ce qui avait été examiné ; seules les vraies arrivées passent |
| Première vue d'une boîte de réception (migration, compte ajouté) | le repère est posé au plus grand UID présent, et **rien n'est déplacé** : l'existant ne bouge que sur un geste |
| Première moisson **coupée** — coupure du serveur, job annulé, qui rend la main sans erreur | `folders.synced_at` est vide : la boîte est laissée de côté, ni repère ni passe, jusqu'à une moisson allée au bout. Sans ça, le repère posé au milieu de l'historique ferait du reste — moissonné ensuite, au-dessus de lui — des arrivées |

Le repère avance jusqu'au plus grand UID **examiné**, jamais jusqu'au plus grand présent : une
copie moissonnée pendant la passe serait sautée sans avoir été vue.

À la migration, tous les messages existants reçoivent `filtered = 1` (la colonne est ajoutée à 0,
puis mise à 1 : un défaut à 1 marquerait aussi chaque message inséré ensuite).

Un message déjà promis à un déplacement — un geste en attente, un autre filtre — n'est pas
candidat : la passe lit les copies à travers `shown_refs`, comme la liste. Sans ça, un filtre
**remplacerait** la cible d'un déplacement demandé à la main, la ligne `pending` étant remplacée
par le dernier geste.

## La passe

`mailcore::filters::update(store, account)`, appelée par `maild` dans le job de synchronisation,
après la moisson, à côté de l'index, des fils et du carnet. Elle ne fait pas échouer la moisson :
le courrier est arrivé, c'est ce que l'utilisateur attendait.

1. **Bornée par ce qui était en attente à son début** — la leçon du carnet : une boucle de fond
   qui ne finit jamais est pire qu'un résultat faux.
2. Pour chaque candidat, les filtres actifs du compte dans l'ordre de `position`. **Le premier
   qui correspond gagne** : un message ne va qu'à un endroit.
3. Les correspondances d'une même cible sont mises en file ensemble, par
   `Store::request_moves`, **puis** les candidats examinés sont marqués et le repère avancé, dans
   la même transaction que le marquage. L'ordre inverse perdrait un déplacement à une coupure ;
   celui-ci le redemande, et une demande répétée remplace la ligne `pending` sans doublon.
4. Si quelque chose a été mis en file, une synchronisation du compte est remise en file — un job
   **en file**, le seul qui couvre ce qui arrive après — : la poussée est le pré-passage de la
   synchronisation, et sans ça le message attendrait la prochaine arrivée, ou vingt-quatre
   minutes. Pas de boucle : au passage suivant, tout est marqué.

**La comparaison se fait en Rust**, avec `to_lowercase` : le `lower()` de SQLite ne replie que
l'ASCII, et « Éloïse » ne correspondrait jamais.

| Champ | Lu dans | `est` | `contient` | `finit par` |
|---|---|---|---|---|
| expéditeur | `messages.from_addr`, `from_name` | l'adresse | l'adresse ou le nom | l'adresse |
| destinataires | `To` et `Cc` du blob | une des adresses | une adresse ou un nom | une des adresses |
| sujet | `messages.subject` | le sujet | le sujet | le sujet |

Les destinataires ne sont pas dans le store : ils se lisent dans le blob, **seulement si un filtre
actif du compte en a besoin**, et seulement les en-têtes — un préfixe borné (64 Kio) du flux
décompressé, jusqu'à la première ligne vide. Un en-tête malformé ne correspond à rien ; il ne fait
pas échouer la passe.

## Quand la cible ne va plus

Personne ne regarde un filtre qui échoue. Deux endroits où il peut échouer, et deux surfaces :

- **à la mise en file** — dossier d'un autre compte, vue Gmail : `request_moves` refuse. Le filtre
  compte le refus et garde la dernière phrase (`filters.refused`, `filters.last_refusal`) ;
- **à la poussée** — dossier supprimé ou renommé chez le serveur : la ligne de déplacement passe à
  `refused`. Elle porte le filtre qui l'a demandée (`moves.filter_id`), et l'écran des filtres
  montre, par filtre, les déplacements refusés avec leur phrase.

Dans les deux cas **le message reste visible** dans la boîte de réception : `shown_refs` ne cache
pas une ligne `refused`. Un filtre cassé ne fait jamais disparaître le courrier qui arrive. Un
dossier cible retiré du store rend le filtre inactif (`target_id` à `NULL`), avec sa raison.

## Une fois lu — version 21, le 2026-12-21

Demandé par l'utilisateur en triant une boîte : ranger automatiquement, **mais seulement une fois
le message lu**. Un filtre porte donc un réglage (`filters.after_read`) : à l'arrivée, comme
jusqu'ici, ou une fois lu. Décidé le même jour : **un filtre ne supprime toujours pas** —
l'utilisateur a écarté la suppression automatique, même après lecture.

**Décider à l'arrivée, agir à la lecture.** La passe d'arrivée est inchangée : elle examine,
marque `messages.filtered` et avance le repère. Quand le filtre qui gagne est « une fois lu » et
que la copie n'est pas lue, elle range une **attente** (`filter_waits`) au lieu de demander le
déplacement, dans la même transaction que le marquage. Laisser le message non examiné pour le
reprendre plus tard ferait d'un filtre écrit après coup un filtre qui range l'existant — ce que le
test 1 interdit. Le premier qui correspond gagne toujours : un message non lu pris par un filtre
« une fois lu » n'est pas offert au suivant.

**« Lu », c'est le `\Seen` de la copie de la boîte de réception** (`remote_uids.flags`) : ouvert
dans mailcore — la marque y est posée avant d'être poussée —, dans Thunderbird ou chez le
fournisseur, que la synchronisation relit. La passe des attentes tourne au **début** de chaque
passe de filtres, avant les arrivées, et sa première question est un `EXISTS` : presque toujours
non. Elle ne tourne **que** dans la synchronisation, jamais à l'ouverture d'un message : un
message qui disparaîtrait de la liste pendant qu'on le lit, et que « marquer non lu » ne pourrait
plus retenir, serait pire qu'un délai. Le délai réel est donc celui de la **synchronisation
suivante** du compte — une arrivée, une annonce d'`IDLE`, ou l'échéance périodique.

**L'attente est désignée par le message**, jamais par l'UID (une renumérotation donne l'UID à un
autre), avec trois cascades : boîte, message, filtre. **Tout ce qui est douteux laisse le message
où il est**, et clôt l'attente :

| Cas | Ce qui se passe |
|---|---|
| Lu | rangé, avec le `\Seen` poussé d'abord (`mailsync::moves::push_account`) : il n'arrive pas non lu dans son dossier |
| Remarqué non lu avant la passe | attend encore |
| Rangé ailleurs à la main, ou un geste déjà en file | attente close, rien demandé : le geste gagne |
| Filtre supprimé, mis en pause, repassé « à l'arrivée », sans cible, ou qui ne correspond plus après une modification | attente close, le message reste dans la boîte de réception |
| Déplacement refusé à la mise en file | attente close, le refus se lit sur le filtre ; pas de refus répété à chaque passage |

Le filtre est **relu** à chaque passe, jamais mémorisé avec l'attente : c'est la règle telle
qu'elle est au moment de ranger qui décide.

**Ce que coûtent les attentes.** Chaque passe les relit toutes : des lettres qu'on ne lit jamais
s'accumulent. `cargo xtask measure-filters` mesure le pire cas, toute une boîte de trente mille
messages en attente, non lue. Le premier relevé a donné **25 s par synchronisation** : sans
statistiques, SQLite parcourait toute la boîte de réception pour chaque attente, par la clé
`(folder_id, uid)`. Avec `INDEXED BY remote_uids_message`, **39 à 48 ms** (Windows, première
exécution jetée, machine pas tout à fait au repos — les autres lignes du banc étaient 50 % plus
lentes que le relevé du 2026-12-10). Une passe où rien n'est tranché n'ouvre aucune transaction
d'écriture.

**Un client d'avant la version 21** ne connaît pas le réglage : `filters.save` sans `after_read`
**garde** celui du filtre remplacé, et un filtre neuf range à l'arrivée. Sans ça, la coquille
d'hier ferait d'un filtre « une fois lu » un filtre qui range le courrier avant qu'on l'ait vu.

**« Appliquer à la boîte de réception »** traite l'existant comme s'il venait d'arriver : ce qui
est lu part, ce qui ne l'est pas attend sa lecture. Le comptage le dit (`waiting` dans le bilan),
l'essai à blanc n'écrit aucune attente, et le brouillon de `filters.count` compte pareil.

Tests (`crates/mailsync/tests/filtres.rs`, « une fois lu ») : une arrivée non lue attend puis part
une fois lue chez le serveur ; lue dans mailcore, elle part avec `\Seen` poussé d'abord ; lue à
l'arrivée, elle part tout de suite ; remarquée non lue, elle attend ; rangée à la main, elle n'est
jamais reprise ; pause, suppression, retour « à l'arrivée » ou condition changée la laissent ; un
client d'avant garde le réglage ; le premier filtre gagne ; l'application à la main sépare lu et non
lu. Huit sabotages — dont la poussée de `\Seen` retirée — sont tous tombés sur au moins un test.

## Le journal

Les valeurs d'un filtre sont des adresses et des noms ; le nom d'un dossier est tapé par
l'utilisateur. Le journal ne porte **que des nombres** : compte, filtres actifs, candidats,
déplacements mis en file, refus. Un test capture le journal d'une passe qui déplace et y cherche
la valeur de la condition, le nom du dossier et le sujet du message — la forme de
`crates/mailsync/tests/deplacement_journal.rs`.

## La surface

- **API** (`mailapi`) : `filters.list`, `filters.save` (création ou modification ; un filtre
  neuf passe en dernier), `filters.reorder` (l'ordre complet d'un compte — un ordre qui oublie un
  filtre est refusé, pour qu'un client à la liste ancienne n'en perde pas), `filters.delete`,
  `filters.apply` (`dry_run` : combien ; sinon, mis en file). **`filters.apply` rend un job**
  (`kind` `filter`), dont le bilan chiffré arrive dans `Job::filter` : servie en ligne, sous le
  verrou de la boîte, une condition sur les destinataires coûtait plusieurs secondes sur trente
  mille messages (`cargo xtask measure-filters`, Windows, premier relevé pris sur une machine qui
  n'était pas au repos : l'ordre de grandeur, pas un chiffre) — autant de secondes sans une page pour
  tous les clients. Le job réel pousse lui-même ce qu'il a mis en file ; annulé, il n'a rien
  écrit. `filters.count` (depuis le 2026-12-11) compte ce qu'un filtre **pas encore écrit**
  prendrait, pour qui doit décider de l'écrire : mêmes paramètres que `filters.save` sans `id`,
  mêmes refus, un job lui aussi, et **rien d'écrit par construction** — aucune ligne `filters`,
  une mise en file demandée seulement à blanc (`mailcore::filters::count_draft`). Le brouillon
  n'est pas dans le genre du job, donc pas dans `jobs.list` : ses valeurs sont des adresses.
  Validation à l'écriture : la cible
  est un dossier **du même compte**, ni la boîte de réception, ni la corbeille, ni les
  indésirables — le fournisseur vide ces deux-là, et y ranger serait supprimer à terme sur la foi
  d'un `From` falsifiable ; au moins une condition, au plus
  trente-deux ; aucune valeur vide, trop longue ou porteuse d'un caractère de contrôle. **Une vue
  Gmail** (`\All`, `\Flagged`, `\Important`) n'est **pas** refusée à l'écriture : le store ne
  garde pas les attributs du `LIST`, et un rôle deviné sur un nom ne vaut pas une déclaration du
  serveur (la règle de `mailsync::moves`). Elle est refusée à la poussée, avec sa phrase, sur le
  filtre — le chemin d'une cible supprimée, et le message reste visible.
- **Aucun outil MCP.** Un filtre déplace : la liste des outils reste close, et son test le
  vérifie déjà.
- **La coquille** : une section « Filtres » dans les paramètres, par compte — la liste, le
  formulaire (nom, conditions, toutes ou l'une, dossier cible, actif), et « Appliquer à la boîte
  de réception », qui dit combien de messages partiraient avant de demander. Elle passe par
  l'API : c'est le démon distant qui tient le store.

## Les tests

Chacun avec son contrôle négatif — une version qui fabrique le défaut et fait tomber le test :

1. l'existant à la migration n'est jamais déplacé ; un filtre ajouté ne s'applique pas
   rétroactivement sans « Appliquer » ;
2. une arrivée qui correspond part vers la cible, contre `mailfake` : `UID MOVE` au journal du
   serveur, aucune purge de boîte ;
3. Gmail : « Tous les messages » moissonné avant `INBOX`, puis `INBOX` au passage suivant — le
   message est filtré ;
4. un message remis dans la boîte de réception après un filtre n'est pas redéplacé ;
5. une renumérotation ne refiltre que les vraies arrivées ;
6. le premier filtre qui correspond gagne, un filtre inactif ne compte pas ;
7. « Éloïse » en majuscules et en minuscules ; `finit par` est un suffixe, comme dans
   Thunderbird — `@exemple.fr` désigne le domaine, `exemple.fr` prend aussi `nonexemple.fr`, et
   l'écran le dit ;
8. des en-têtes `To`/`Cc` malformés ne correspondent à rien et n'arrêtent pas la passe ;
9. une cible refusée laisse le message visible, et le refus se lit sur le filtre ;
10. un message déjà promis à un déplacement manuel garde sa cible ;
11. la passe est bornée : retirer le marquage ne la fait pas pendre ;
12. le journal ne contient ni valeur, ni dossier, ni sujet ;
13. un message ramené dans la boîte de réception par un geste n'en est pas ressorti.

14. une première moisson coupée ne fait pas du reste de l'historique des arrivées ;
15. la corbeille et les indésirables sont refusés en cible, et l'écran ne les propose pas.

Écrits le 2026-12-10 : `crates/mailsync/tests/filtres.rs` (1 à 6, 9, 10, 13 à 15 et l'application
à la main), `filtres_journal.rs` (12), les tests unitaires de `mailcore::filters` (7, 8), le test
des méthodes dans `maild::api::jsonrpc` et ceux de l'écran (`mail-shell::filters`). Le
2026-12-11 : une arrivée sans filtre actif est examinée quand même, donc un filtre écrit après
coup ne la range pas ; le comptage d'un brouillon égale l'essai à blanc du même filtre écrit, et
n'écrit rien. Dix-sept sabotages — dont le marquage retiré, qui ne fait **pas** pendre la passe (11) : le repère
de fin est lu à son début et le curseur avance par UID — sont tous tombés sur au moins un test.
