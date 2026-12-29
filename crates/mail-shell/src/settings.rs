//! La page de paramètres : les comptes, et par où ils lisent et envoient.
//!
//! ## Pourquoi une page et pas seulement `mail account …`
//!
//! Le secret. En ligne de commande il passe par un terminal — donc par un historique, une table
//! de processus, un `script` qui enregistre la session. Ici il va du clavier au trousseau du
//! système sans que personne d'autre le voie, et surtout sans passer par quelqu'un qui écrit la
//! commande à la place de l'utilisateur.
//!
//! ## Rien de tout ça ne passe par l'API
//!
//! C'est la règle de `Link::stage`, appliquée à un secret au lieu d'un chemin. Une méthode
//! `accounts.add` voudrait dire qu'un client qui détient le jeton du démon peut écrire dans le
//! **trousseau de la machine du démon** — et que le secret traverse le JSON-RPC pour y arriver.
//! La CLI refuse déjà `mail account …` en mode `--daemon`, pour cette raison exacte ; la page la
//! refuse pareillement, et le dit.
//!
//! Même raisonnement pour la lecture : `accounts.list` ne rend **ni hôte ni port** — critère 7
//! de `docs/PHASE-3.md` — et ce n'est pas une omission à corriger. Un client distant n'a aucune
//! raison de connaître l'infrastructure de lecture de quelqu'un. La page, elle, est dans le même
//! processus que le store, donc elle lit directement.
//!
//! ## Le trousseau survit au store
//!
//! Découvert le 2026-09-11 : le store de production était vide, et les cinq entrées du
//! Credential Manager étaient intactes. Redéclarer un compte OAuth2 aurait refait un
//! consentement complet — navigateur, identifiant client, écran du fournisseur — pour aboutir
//! au jeton déjà rangé. La page demande donc `mailauth::session::has_secret` **avant** de
//! demander quoi que ce soit à l'utilisateur, et un compte dont le secret est là se réadopte
//! sans qu'on lui demande rien.

use crate::spoken::Spoken as _;

/// La largeur d'un champ seul sur sa ligne.
const FIELD: f32 = 420.0;

/// Un compte, tel que la page a besoin de le voir.
///
/// Local, et sans équivalent dans `mailapi::dto` : voir l'en-tête du module.
#[derive(Debug, Clone)]
pub struct AccountDetail {
    /// L'identifiant, celui que `mail account list` affiche.
    pub id: i64,
    /// Le nom lisible.
    pub name: String,
    /// Le serveur de lecture, `hôte:port`.
    pub server: String,
    /// L'identifiant présenté au serveur.
    pub username: String,
    /// `tls` ou `starttls`.
    pub security: String,
    /// `password` ou `oauth2`.
    pub auth: String,
    /// Vrai si le trousseau porte de quoi authentifier ce compte.
    ///
    /// **Sa présence, jamais sa valeur.** Voir `mailauth::is_stored`.
    pub secret: bool,
    /// Le serveur de soumission, quand il y en a un. `None` veut dire « ce compte ne peut pas
    /// envoyer », et c'est un état valide.
    pub submission: Option<String>,
    /// Faux quand la synchronisation est en pause.
    pub enabled: bool,
}

/// Ce que le formulaire de déclaration a rassemblé.
///
/// ## `Debug` est écrit à la main, et c'est une règle du projet
///
/// `#[derive(Debug)]` sur un type qui porte un secret est le **défaut dangereux** : il a déjà
/// affiché le mot de passe de `Credential`, des deux côtés du projet. Ici, `Request` dérive
/// `Debug` et une demande qui échoue peut se retrouver dans un journal.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AccountForm {
    /// Nom d'hôte du serveur IMAP.
    pub host: String,
    /// Port, vide pour le défaut du mode de chiffrement.
    pub port: String,
    /// L'identifiant présenté au serveur, en général l'adresse complète.
    pub username: String,
    /// `tls` ou `starttls`. Il n'y a pas de mode en clair.
    pub security: String,
    /// `password` ou `oauth2`.
    pub auth: String,
    /// Le secret, **seulement s'il faut l'écrire**. Vide quand le trousseau en a déjà un.
    pub secret: String,
    /// Le serveur d'envoi **que Thunderbird nomme** pour cette adresse, écrit avec le compte. Jamais
    /// déduit du serveur de réception ; `None` : rien n'est écrit, il se choisit après.
    pub submission: Option<SubmissionForm>,
}

impl std::fmt::Debug for AccountForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Tout sauf le secret, dont même la longueur ne sort pas — elle dit quelque chose.
        f.debug_struct("AccountForm")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("security", &self.security)
            .field("auth", &self.auth)
            .field("submission", &self.submission)
            .field(
                "secret",
                &if self.secret.is_empty() {
                    ""
                } else {
                    "<masqué>"
                },
            )
            .finish()
    }
}

impl AccountForm {
    /// Un formulaire vide, prérempli avec les défauts les plus sûrs.
    #[must_use]
    pub fn new() -> Self {
        Self {
            security: "tls".to_owned(),
            auth: "password".to_owned(),
            ..Self::default()
        }
    }
}

/// Ce que le formulaire de consentement OAuth2 a rassemblé.
///
/// ## L'identifiant client n'est pas un secret, le secret client est traité comme s'il l'était
///
/// L'identifiant apparaît dans l'URL de consentement, que le navigateur affiche : le masquer
/// serait du théâtre. Le secret client, chez Google, n'en est pas un au sens cryptographique —
/// une application installée le porte dans son binaire, et c'est la raison d'être de PKCE. Mais
/// il a la forme d'un identifiant, et demander à l'utilisateur de distinguer deux régimes de
/// confidentialité pour deux valeurs collées l'une à l'autre dans la même console est le genre
/// de nuance qui finit par coûter une fuite. Un seul régime, le plus strict. C'est déjà le choix
/// de `mail account add`, repris tel quel.
#[derive(Clone, Default)]
pub struct ConsentForm {
    /// Le serveur IMAP, qui détermine le fournisseur.
    pub host: String,
    /// L'identifiant du compte, passé en `login_hint`.
    pub username: String,
    /// L'identifiant client, obtenu dans la console du fournisseur.
    pub client_id: String,
    /// Le secret client. Vide pour un fournisseur qui n'en impose pas — Microsoft, en
    /// application publique. En envoyer un vide fait refuser l'échange, d'où le `filter`.
    pub client_secret: String,
    /// Port de bouclage épinglé, pour un fournisseur qui compare l'URI de redirection.
    pub redirect_port: String,
}

impl std::fmt::Debug for ConsentForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsentForm")
            .field("host", &self.host)
            .field("username", &self.username)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &if self.client_secret.is_empty() {
                    ""
                } else {
                    "<masqué>"
                },
            )
            .field("redirect_port", &self.redirect_port)
            .finish()
    }
}

/// Ce que le formulaire de soumission a rassemblé.
///
/// Pas de secret ici, et c'est le point : celui de l'envoi est celui de la lecture, déjà dans le
/// trousseau. `Debug` peut donc être dérivé, contrairement à [`AccountForm`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubmissionForm {
    /// Le compte concerné.
    pub account: i64,
    /// Nom d'hôte du serveur de soumission.
    pub host: String,
    /// Port, vide pour le défaut du mode de chiffrement.
    pub port: String,
    /// `tls` (465) ou `starttls` (587).
    pub security: String,
}

/// Un compte que Thunderbird connaît, prêt à remplir le formulaire.
#[derive(Debug, Clone)]
pub struct Known {
    pub address: String,
    pub form: AccountForm,
    /// Le coffre du système a déjà son mot de passe. Sa présence, jamais sa valeur.
    pub stored: bool,
}

impl From<maild::config::Mailbox> for Known {
    fn from(it: maild::config::Mailbox) -> Self {
        // Pas chiffré là-bas : ici si, au port d'usage. Au pire la connexion échoue, et le dit.
        let secured = it.reading.security.is_some();
        let security = it.reading.security.unwrap_or("tls");
        let port = it.reading.port.filter(|_| secured).map(|it| it.to_string());
        let port = port.filter(|it| *it != reading_port(security));
        Self {
            address: it.address,
            stored: false,
            form: AccountForm {
                host: it.reading.host,
                port: port.unwrap_or_default(),
                username: it.username,
                security: security.to_owned(),
                auth: if it.oauth { "oauth2" } else { "password" }.to_owned(),
                secret: String::new(),
                submission: it.sending.and_then(|it| {
                    Some(SubmissionForm {
                        account: 0,
                        host: it.host,
                        port: it.port.map_or_else(String::new, |it| it.to_string()),
                        security: it.security?.to_owned(),
                    })
                }),
            },
        }
    }
}

/// Un compte par le navigateur ne s'ajoute d'ici que si l'accès a déjà été donné. **Avec l'issue** : le
/// mot de passe, que le fournisseur peut refuser — rien ne promet donc que ça marchera.
pub const NO_CONSENT: &str = "Cette connexion ne marche que si l'accès a déjà été donné sur cet \
                              ordinateur. Sinon, dans « Réglages avancés », choisissez « mot de \
                              passe » : beaucoup de fournisseurs en créent un spécial pour les \
                              logiciels de courrier.";

/// Où en est l'ajout d'un compte, à côté de ce qui est tapé.
#[derive(Debug, Default)]
pub struct Entry {
    /// On demande d'abord l'adresse.
    address: bool,
    /// Le compte est neuf : « Retour » y ramène.
    adding: bool,
    /// Repris de Thunderbird, et dit.
    known: bool,
    /// Les serveurs sont à l'écran. Collant : un champ ne disparaît pas sous la main.
    servers: bool,
    /// Le mot de passe se lit.
    visible: bool,
    /// Le serveur et l'identifiant dont le coffre a déjà le mot de passe.
    stored: Option<(String, String)>,
}

/// Ce que la page relève pendant le dessin, et que l'interface exécute après.
///
/// Le même motif que `Pending` dans la fenêtre de rédaction : la page reçoit de quoi dessiner,
/// pas de quoi décider.
#[derive(Debug, Default)]
pub enum Outcome {
    /// Rien à faire.
    #[default]
    Idle,
    /// Demander ce que Thunderbird connaît : l'ajout d'un compte vient de s'ouvrir.
    Adding,
    /// Déclarer, ou redéclarer, un compte.
    Declare(Box<AccountForm>),
    /// Écrire le serveur de soumission d'un compte.
    Submission(Box<SubmissionForm>),
    /// Oublier le secret d'un compte et mettre sa synchronisation en pause.
    ///
    /// Il n'y a pas de variante « relire » : la page lit à l'ouverture et après chaque
    /// écriture, et en mode embarqué la coquille est le seul écrivain. Un bouton pour un cas
    /// qui ne se produit pas est du bruit dans un écran qui parle de secrets.
    Forget(i64),
    /// Moissonner ce compte.
    ///
    /// ## Pourquoi il est ici, alors que ce n'est pas un paramètre
    ///
    /// Parce que c'est l'étape suivante, et qu'elle n'existait nulle part dans la coquille :
    /// un compte déclaré sans dossiers ne montre rien, et l'utilisateur devait ouvrir un
    /// terminal pour `mail sync`. Une page de configuration qui laisse son travail à moitié
    /// fait renvoie à l'outil qu'elle était censée remplacer.
    ///
    /// Celle-ci **passe** par l'API, contrairement à ses voisines : `jobs.start` existe, elle
    /// ne touche à aucun secret, et le démon sait déjà la servir.
    Sync(i64),
    /// Obtenir un jeton OAuth2 neuf : navigateur, consentement, échange.
    Consent(Box<ConsentForm>),
}

/// L'état de la page.
#[derive(Debug, Default)]
pub struct Page {
    /// Les comptes, tels que le dernier relevé les a vus.
    pub accounts: Vec<AccountDetail>,
    /// Le formulaire de déclaration, quand il est ouvert.
    pub declaring: Option<AccountForm>,
    /// Les comptes de Thunderbird, une fois « Ajouter un compte » ouvert.
    pub known: Vec<Known>,
    /// Où en est ce formulaire.
    pub entry: Entry,
    /// Le formulaire de soumission, quand il est ouvert.
    pub submitting: Option<SubmissionForm>,
    /// Le formulaire de consentement OAuth2, quand il est ouvert.
    pub consenting: Option<ConsentForm>,
    /// L'URL de consentement, quand un consentement est en cours.
    ///
    /// **Affichée, pas seulement ouverte dans le navigateur.** L'ouverture peut échouer — pas
    /// de navigateur par défaut, session distante — et cette adresse est alors le seul moyen de
    /// finir. C'est la même raison qui la fait imprimer par `mail account add`.
    pub consent_url: Option<String>,
    /// Le compte dont on vient de demander l'oubli, en attente de confirmation.
    ///
    /// Une confirmation, parce que le geste efface un secret : le refaire demande un mot de
    /// passe applicatif ou un consentement complet.
    pub forgetting: Option<i64>,
    /// Ce que la dernière écriture a répondu.
    pub message: Option<String>,
    /// Vrai si la dernière réponse était un refus.
    pub failed: bool,
    /// Vrai quand le service est distant : la page ne peut alors rien écrire.
    pub remote: bool,
    /// Le répertoire du journal, quand ce lancement a pu y ouvrir son fichier — `crate::journal`.
    ///
    /// Sur cette page parce que c'est là qu'on vient quand quelque chose ne marche pas : un
    /// journal dont personne ne sait où il est ne sert pas plus qu'aucun journal.
    pub journal: Option<camino::Utf8PathBuf>,
    /// La question posée quand on ferme sur un formulaire pas enregistré.
    pub leaving: crate::leaving::Leaving,
}

/// L'hôte de soumission le plus probable pour un hôte de lecture.
///
/// **Une suggestion, jamais une valeur écrite.** `imap.gmail.com` → `smtp.gmail.com` est vrai,
/// et la déduction marche jusqu'au jour où elle échoue : ce jour-là elle envoie le message au
/// mauvais endroit. La page la propose dans un bouton que l'utilisateur clique, ce qui en fait
/// son choix et non le nôtre — c'est la même règle que `mail account submission`.
#[must_use]
pub fn suggested_submission(imap_host: &str) -> Option<String> {
    let rest = imap_host.strip_prefix("imap.")?;
    Some(format!("smtp.{rest}"))
}

/// Le début du refus du service distant, `worker::Link::REMOTE_REFUSAL` : la page le dit déjà en
/// tête, avec des mots plus simples.
const REMOTE_REFUSAL: &str = "les comptes se déclarent sur la machine du démon";

impl Entry {
    /// Ce compte a déjà son mot de passe, et le formulaire n'en désigne pas un autre.
    fn has_password(&self, form: &AccountForm) -> bool {
        self.stored
            .as_ref()
            .is_some_and(|(host, name)| host == form.host.trim() && name == form.username.trim())
    }
}

/// De qui le coffre a déjà le mot de passe, pour [`Entry::stored`].
fn stored(form: &AccountForm, stored: bool) -> Option<(String, String)> {
    stored.then(|| (form.host.trim().to_owned(), form.username.trim().to_owned()))
}

impl Page {
    /// Dessine la page et rend ce qu'elle demande.
    ///
    /// Un formulaire ouvert prend toute la page : une seule chose à faire à la fois. L'attente du
    /// navigateur, elle, laisse la liste : elle peut durer cinq minutes.
    pub fn show(&mut self, ui: &mut egui::Ui, names: &crate::names::Names) -> Outcome {
        let mut outcome = Outcome::Idle;

        if self.remote {
            // Un refus qui dit pourquoi, comme celui de `Link::stage`.
            ui.colored_label(
                crate::theme::warn(ui.ctx()),
                "Les comptes se règlent sur l'ordinateur qui relève le courrier : c'est lui qui \
                 garde les mots de passe, et ils ne voyagent pas sur le réseau.",
            );
            ui.add_space(8.0);
        }

        if let Some(message) = self
            .message
            .as_deref()
            .filter(|_| !self.says_it_is_remote())
        {
            let color = if self.failed {
                crate::theme::error(ui.ctx())
            } else {
                ui.visuals().text_color()
            };
            let _ = ui
                .colored_label(color, message)
                .announced(message, self.failed);
            ui.add_space(8.0);
        }

        self.waiting(ui);
        let writing =
            self.declaring.is_some() || self.submitting.is_some() || self.consenting.is_some();
        if writing {
            self.declaration(ui, &mut outcome);
            self.submission(ui, &mut outcome, names);
            self.consent(ui, &mut outcome);
        } else {
            self.list(ui, &mut outcome, names);
            ui.add_space(12.0);
            self.journal(ui);
        }
        outcome
    }

    /// Vrai si un formulaire ouvert porte autre chose que ce que la page y a mis.
    #[must_use]
    pub fn unsaved(&self) -> bool {
        let typed = |it: &str| !it.trim().is_empty();
        self.declaring.as_ref().is_some_and(|form| {
            *form != AccountForm::new()
                && !self.known.iter().any(|it| it.form == *form)
                && !self.accounts.iter().any(|it| form_of(it) == *form)
        }) || self
            .submitting
            .as_ref()
            .is_some_and(|it| typed(&it.host) || typed(&it.port))
            || self.consenting.as_ref().is_some_and(|it| {
                typed(&it.client_id) || typed(&it.client_secret) || typed(&it.redirect_port)
            })
    }

    /// Une écriture a abouti : son formulaire se referme, et **seulement** le sien. Un autre peut
    /// être en cours de frappe — l'attente du navigateur dure cinq minutes. Sur un refus, rien ne
    /// se ferme : ce qui a été tapé reste à corriger.
    pub fn written(&mut self, from: crate::worker::AccountWork) {
        use crate::worker::AccountWork;
        match from {
            AccountWork::Declare => self.declaring = None,
            AccountWork::Submission => self.submitting = None,
            AccountWork::Consent => self.consent_url = None,
            AccountWork::Forget => {}
        }
    }

    /// Vrai si le dernier refus répète ce que la tête de page dit déjà.
    fn says_it_is_remote(&self) -> bool {
        self.remote
            && self
                .message
                .as_deref()
                .is_some_and(|it| it.starts_with(REMOTE_REFUSAL))
    }

    /// Où est le journal, et ce qu'il contient. Replié : on y vient quand quelque chose ne va pas.
    ///
    /// Copier le chemin se fait ici et pas dans un `Outcome` : c'est le presse-papiers, pas une
    /// demande au service, et une page que personne n'a cliquée ne copie rien.
    fn journal(&self, ui: &mut egui::Ui) {
        let header = egui::CollapsingHeader::new("En cas de problème").id_salt("mailcore-journal");
        crate::theme::fold(ui, header, |ui| {
            if self.says_it_is_remote()
                && let Some(message) = &self.message
            {
                // La phrase du service, entière : elle nomme les commandes.
                ui.weak(message);
                ui.add_space(4.0);
            }
            let Some(path) = &self.journal else {
                ui.label(
                    "Ce lancement n'a pas pu ouvrir de journal sur disque : son répertoire ne \
                         se crée pas, ou le fichier ne s'ouvre pas.",
                );
                return;
            };
            ui.label(
                "mailcore note ce qu'il fait dans un journal, un fichier par lancement. Le \
                     plus récent est à joindre à un rapport de panne.",
            );
            // Les phrases d'échec du service disent « voir le journal du démon » : il faut
            // savoir lequel c'est.
            ui.label(if self.remote {
                "Le journal du démon, lui, est sur la machine du démon."
            } else {
                "C'est aussi lui que les messages appellent « le journal du démon »."
            });
            // Ce que le journal contient, sans promettre plus que ce qui est tenu : la phrase
            // d'un refus n'y est pas, celle d'une erreur du système ou du réseau y est.
            ui.label(
                "Relisez-le avant de le joindre : le contenu des messages n'y est pas, mais \
                 il nomme vos serveurs de courrier, et une erreur du système peut y citer autre \
                 chose.",
            );
            ui.horizontal_wrapped(|ui| {
                ui.monospace(path.as_str());
                if ui.button("Copier le chemin").clicked() {
                    ui.ctx().copy_text(path.to_string());
                }
            });
        });
    }

    /// L'attente du navigateur, pendant une autorisation.
    fn waiting(&self, ui: &mut egui::Ui) {
        let Some(url) = &self.consent_url else {
            return;
        };
        ui.strong("Autorisation en cours");
        ui.label(
            "Votre navigateur devrait s'être ouvert. Autorisez l'accès, puis revenez ici : la \
             fenêtre se met à jour toute seule. L'attente expire au bout de cinq minutes.",
        );
        ui.add_space(4.0);
        ui.weak("Si rien ne s'est ouvert, collez cette adresse dans votre navigateur :");
        // Sélectionnable et copiable, comme la source d'un message : un lien qu'on ne peut
        // pas copier ne sert à rien dans le cas précis où on en a besoin.
        let mut shown = url.clone();
        ui.add(
            egui::TextEdit::multiline(&mut shown)
                .font(egui::TextStyle::Monospace)
                .desired_width(f32::INFINITY)
                .desired_rows(3),
        )
        .named("Adresse à ouvrir dans le navigateur");
        ui.add_space(12.0);
    }

    /// Le formulaire de consentement OAuth2.
    fn consent(&mut self, ui: &mut egui::Ui, outcome: &mut Outcome) {
        let Some(form) = &mut self.consenting else {
            return;
        };

        ui.strong(format!("Autoriser l'accès à {}", form.username));
        ui.label(
            "Le fournisseur n'ouvre la boîte qu'à une application que vous avez déclarée chez \
             lui. Il vous a donné ces deux valeurs :",
        );
        ui.add_space(6.0);
        egui::Grid::new("mailcore-consent-form")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label("Identifiant client");
                crate::theme::field(
                    ui,
                    egui::TextEdit::singleline(&mut form.client_id).desired_width(f32::INFINITY),
                )
                .named("Identifiant client")
                .first()
                .on_hover_text(
                    // Dit, parce que l'inverse se suppose : un champ à côté d'un champ masqué a
                    // l'air d'un secret qu'on aurait oublié de masquer.
                    "Ce n'est pas un secret : il apparaît dans l'adresse que le navigateur ouvre.",
                );
                ui.end_row();

                ui.label("Secret client");
                crate::theme::field(
                    ui,
                    egui::TextEdit::singleline(&mut form.client_secret)
                        .password(true)
                        .hint_text("vide si le fournisseur n'en donne pas (Microsoft)")
                        .desired_width(f32::INFINITY),
                )
                .named("Secret client");
                ui.end_row();
            });
        // Les étapes, ici plutôt que dans un lien : quelqu'un qui en est là n'a pas envie de
        // chercher. C'est le texte de `mail account add`, qui a déjà servi.
        let header = egui::CollapsingHeader::new("Où les trouver chez Google ?")
            .id_salt("mailcore-consent-aide");
        crate::theme::fold(ui, header, |ui| {
            ui.label(
                "console.cloud.google.com → créer un projet → activer l'API Gmail → écran de \
                     consentement externe, votre adresse en « utilisateur de test » → Identifiants \
                     → ID client OAuth → « Application de bureau ».",
            );
            ui.label(
                "Tant que cet écran est en mode « test », l'autorisation expire au bout de \
                     sept jours.",
            );
        });
        advanced(
            ui,
            "mailcore-consent-avance",
            "Réglages avancés",
            !form.redirect_port.trim().is_empty(),
            |ui| {
                ui.horizontal(|ui| {
                    ui.label("Port de redirection");
                    crate::theme::field(
                        ui,
                        egui::TextEdit::singleline(&mut form.redirect_port)
                            .hint_text("vide dans le cas normal"),
                    )
                    .named("Port de redirection");
                });
            },
        );

        ui.add_space(6.0);
        let mut cancel = false;
        ui.horizontal(|ui| {
            let ready = !form.client_id.trim().is_empty();
            if ui
                .add_enabled(ready, crate::theme::primary("Ouvrir le navigateur"))
                .on_disabled_hover_text("L'identifiant client, au minimum.")
                .clicked()
            {
                *outcome = Outcome::Consent(Box::new(form.clone()));
            }
            cancel = ui.button("Annuler").clicked();
        });
        if cancel {
            self.consenting = None;
        }
    }

    /// La liste des comptes et ce qu'on peut en faire.
    fn list(&mut self, ui: &mut egui::Ui, outcome: &mut Outcome, names: &crate::names::Names) {
        // À distance la liste est toujours vide : dire « aucun compte » serait faux.
        if self.accounts.is_empty() && !self.remote {
            ui.label("Aucun compte pour l'instant.");
            ui.add_space(6.0);
        }

        let rows = self.accounts.clone();
        for account in &rows {
            ui.push_id(account.id, |ui| {
                named(ui, account, names);
                self.account(ui, account, outcome);
            });
            ui.separator();
        }

        if !self.remote && ui.button("＋ Ajouter un compte…").clicked() {
            self.add();
            *outcome = Outcome::Adding;
        }
    }

    /// Commence un compte neuf, par son adresse.
    fn add(&mut self) {
        self.declaring = Some(AccountForm::new());
        self.message = None;
        self.entry = Entry {
            address: true,
            adding: true,
            ..Entry::default()
        };
    }

    /// Une adresse connue, comme après « Reprendre cette adresse ».
    fn take(&mut self, known: Known) {
        self.entry.stored = stored(&known.form, known.stored);
        self.declaring = Some(known.form);
        self.entry.known = true;
        self.entry.address = false;
    }

    /// Les deux temps de l'ajout, pour les captures. Rien n'est lu ni demandé.
    pub fn stage_new(&mut self, known: Known, password: bool) {
        self.add();
        if password {
            self.take(known);
        } else {
            self.known = vec![known];
        }
    }

    /// Reprend un compte déclaré : il ne manque que son mot de passe.
    fn again(&mut self, account: &AccountDetail) {
        let form = form_of(account);
        self.message = None;
        self.entry = Entry {
            stored: stored(&form, account.secret),
            ..Entry::default()
        };
        self.declaring = Some(form);
    }

    /// Un compte : ce qui l'empêche de marcher, et ses boutons.
    fn account(&mut self, ui: &mut egui::Ui, account: &AccountDetail, outcome: &mut Outcome) {
        if account.auth.is_empty() {
            // Ni serveur ni mot de passe à lui donner : le service refuserait chaque geste.
            ui.weak("Courrier importé : ce compte ne reçoit rien de nouveau et n'envoie pas.");
            return;
        }

        // **Seulement ce qui ne va pas.** Un compte qui marche n'a rien à dire ; ses serveurs sont
        // dans « Plus ».
        let warn = crate::theme::warn(ui.ctx());
        if !account.enabled {
            ui.colored_label(warn, "En pause : son courrier n'est plus relevé.");
        }
        let oauth = account.auth == "oauth2";
        // **La présence du secret, jamais sa valeur.** Un compte sans secret ne synchronisera
        // pas, et le silence là-dessus ferait chercher la panne du mauvais côté.
        if !account.secret {
            ui.colored_label(
                warn,
                if oauth {
                    "L'accès n'est pas autorisé : le courrier ne peut pas être relevé."
                } else {
                    "Mot de passe manquant : le courrier ne peut pas être relevé."
                },
            );
        }
        if account.submission.is_none() {
            // Pas une erreur : un compte qui ne peut pas envoyer est un état valide, et c'est
            // exactement ce que `can_send` dit à la fenêtre de rédaction.
            ui.weak("Reçoit seulement : pas de serveur d'envoi.");
        }

        ui.horizontal_wrapped(|ui| {
            let writable = !self.remote;
            // La moisson est offerte même à distance : c'est une tâche de fond du démon, qui lit
            // son propre trousseau. La même exception que `mail sync --daemon`.
            if ui
                .add_enabled(
                    account.secret && account.enabled,
                    egui::Button::new("Synchroniser"),
                )
                .on_disabled_hover_text(if account.secret {
                    "Ce compte est en pause : le reconnecter le réactive."
                } else {
                    "Rien pour ouvrir la boîte : la connexion échouerait."
                })
                .on_hover_text(
                    "Relève le courrier maintenant. La progression s'affiche dans « Entretien ».",
                )
                .clicked()
            {
                *outcome = Outcome::Sync(account.id);
            }

            // **Le geste que l'alerte appelle est à portée de clic** ; les autres sont dans
            // « Plus ».
            if writable {
                // Toujours là, même quand un jeton existe : la page sait qu'il y en a un, pas
                // qu'il a expiré. Le service nomme ce bouton dans ses refus — `maild::outbox`.
                if oauth
                    && ui
                        .button("Autoriser l'accès…")
                        .on_hover_text(
                            "Redemande l'accès au fournisseur, dans le navigateur, quand \
                             l'autorisation manque ou a expiré.",
                        )
                        .clicked()
                {
                    self.consenting = Some(consent_of(account));
                }
                // En pause avec son autorisation, il ne reste qu'à le réactiver. Même raison que
                // plus haut pour le mot de passe : un refus du fournisseur ne se voit pas d'ici.
                let paused = !account.enabled && (!oauth || account.secret);
                if paused || (!oauth && !account.secret) {
                    if ui
                        .button("Reconnecter…")
                        .on_hover_text("Enregistre ce compte à nouveau, ce qui le réactive.")
                        .clicked()
                    {
                        self.again(account);
                    }
                } else if !oauth
                    && ui
                        .button("Changer le mot de passe…")
                        .on_hover_text("Si votre fournisseur refuse celui qui est enregistré.")
                        .clicked()
                {
                    self.again(account);
                }
                if account.submission.is_none() && ui.button("Serveur d'envoi…").clicked() {
                    self.submitting = Some(submission_of(account.id));
                }
            }

            let more = ui.button("Plus");
            crate::theme::menu(&more).show(|ui| {
                ui.set_min_width(180.0);
                if writable {
                    self.rare(ui, account);
                    ui.separator();
                }
                details(ui, account);
            });
        });

        // Hors du menu, qui se ferme au clic : la question doit rester à l'écran.
        if self.forgetting == Some(account.id) {
            ui.add_space(4.0);
            ui.colored_label(
                warn,
                "Oublier le mot de passe ou l'autorisation de ce compte, et ne plus relever son \
                 courrier ? Le courrier déjà téléchargé reste. Revenir en arrière demandera le mot \
                 de passe, ou une nouvelle autorisation.",
            );
            ui.horizontal(|ui| {
                if crate::settle::button(ui, ("oublier", account.id), "Oui, oublier") {
                    *outcome = Outcome::Forget(account.id);
                    self.forgetting = None;
                }
                if ui.button("Annuler").clicked() {
                    self.forgetting = None;
                }
            });
        }
    }

    /// Les gestes rares d'un compte, dans son menu « Plus ».
    fn rare(&mut self, ui: &mut egui::Ui, account: &AccountDetail) {
        if account.submission.is_some() && ui.button("Serveur d'envoi…").clicked() {
            self.submitting = Some(submission_of(account.id));
            ui.close();
        }
        if ui
            .button("Oublier…")
            .on_hover_text("Efface le mot de passe ou l'autorisation, et met le compte en pause.")
            .clicked()
        {
            self.forgetting = Some(account.id);
            ui.close();
        }
    }

    /// Le formulaire de déclaration.
    fn declaration(&mut self, ui: &mut egui::Ui, outcome: &mut Outcome) {
        let Some(form) = &mut self.declaring else {
            return;
        };

        if self.entry.address {
            self.address(ui);
            return;
        }
        let entry = &mut self.entry;
        // Un serveur à taper, ou un réglage inhabituel, ne se replie pas.
        entry.servers |= form.host.trim().is_empty() || is_unusual(form) && !entry.known;

        ui.heading(if entry.adding {
            "Ajouter un compte"
        } else {
            "Reconnecter un compte"
        });
        ui.add_space(10.0);
        if form.auth == "oauth2" {
            ui.label(&form.username);
            // Dit **avant** le clic, et pas en refus après : la page ne sait pas encore si le
            // trousseau a le jeton, mais elle sait qu'elle ne saura pas en obtenir un.
            ui.weak(NO_CONSENT);
        } else {
            ui.label(match form.username.trim() {
                "" => "Mot de passe".to_owned(),
                name => format!("Mot de passe de {name}"),
            });
            crate::theme::field(
                ui,
                egui::TextEdit::singleline(&mut form.secret)
                    .password(!entry.visible)
                    .desired_width(FIELD),
            )
            .named("Mot de passe")
            .first();
            if entry.has_password(form) {
                ui.weak("Un mot de passe est déjà enregistré ; laissez vide pour le garder.");
                ui.add_space(4.0);
            }
            crate::theme::check(ui, &mut entry.visible, "Montrer le mot de passe");
            ui.weak("Il va dans le coffre du système, jamais dans un fichier.");
            ui.add_space(6.0);
            ui.label(
                "Refusé ? Certains fournisseurs demandent un mot de passe spécial pour les \
                 logiciels de courrier. Il se crée sur leur site, à la page « Sécurité ».",
            );
        }
        ui.add_space(8.0);
        ui.separator();
        if entry.servers {
            servers(ui, form);
        } else {
            entry.servers = told(ui, form, entry.known);
        }

        ui.add_space(10.0);
        // Le drapeau est relevé pendant le dessin et appliqué après : la fermeture emprunte
        // `form`, qui vit dans `self.declaring`, et effacer le champ pendant qu'on le dessine
        // n'est pas plus permis ici qu'ailleurs. Le même motif que `Pending`.
        let adding = entry.adding;
        let (save, leave) = if adding {
            ("Ajouter ce compte", "Retour")
        } else {
            ("Enregistrer", "Annuler")
        };
        let mut cancel = false;
        ui.horizontal(|ui| {
            let ready = !form.host.trim().is_empty() && !form.username.trim().is_empty();
            if ui
                .add_enabled(ready, crate::theme::primary(save))
                .on_disabled_hover_text("Une adresse et un serveur, au minimum.")
                .clicked()
            {
                *outcome = Outcome::Declare(Box::new(form.clone()));
            }
            cancel = ui.add(crate::theme::link(ui, leave)).clicked();
            if !ready {
                ui.weak("Une adresse et un serveur, au minimum.");
            }
        });
        if cancel && adding {
            // L'adresse reste, le mot de passe tapé pour elle non.
            form.secret.clear();
            self.entry = Entry {
                address: true,
                adding: true,
                ..Entry::default()
            };
        } else if cancel {
            self.declaring = None;
        }
    }

    /// L'adresse d'abord : celles de Thunderbird en un clic, ou une autre.
    fn address(&mut self, ui: &mut egui::Ui) {
        let Some(form) = &mut self.declaring else {
            return;
        };
        ui.heading("Ajouter un compte");
        ui.add_space(10.0);
        // Un compte importé, lui, n'a pas de serveur : il reste à déclarer.
        let declared = |it: &Known| {
            let same = |known: &AccountDetail| {
                !known.auth.is_empty() && known.username.eq_ignore_ascii_case(&it.form.username)
            };
            self.accounts.iter().any(same)
        };
        let known: Vec<&Known> = self.known.iter().filter(|it| !declared(it)).collect();
        let mut taken = None;
        if !known.is_empty() {
            ui.label(egui::RichText::new("Thunderbird est déjà sur cet ordinateur").strong());
            ui.weak(match known.len() {
                1 => "Il connaît une adresse de plus. Rien n'y sera modifié.".to_owned(),
                n => format!("Il connaît {n} adresses de plus. Rien n'y sera modifié."),
            });
            ui.add_space(6.0);
            for (rank, it) in known.iter().enumerate() {
                ui.push_id(rank, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(&it.address);
                        let right = egui::Layout::right_to_left(egui::Align::Center);
                        ui.with_layout(right, |ui| {
                            // Un seul bouton plein par écran.
                            let label = "Reprendre cette adresse";
                            let button = crate::theme::primary(label).only_if(rank == 0);
                            if ui.add(button).clicked() {
                                taken = Some((*it).clone());
                            }
                        });
                    });
                });
                ui.add_space(4.0);
            }
            ui.separator();
            ui.add_space(6.0);
        }

        ui.label(if known.is_empty() {
            "Adresse e-mail"
        } else {
            "Ou une autre adresse"
        });
        let field = egui::TextEdit::singleline(&mut form.username)
            .desired_width(FIELD)
            .hint_text("marie@exemple.fr");
        let field = crate::theme::field(ui, field)
            .named("Adresse e-mail")
            .first();
        ui.add_space(8.0);
        let ready = !form.username.trim().is_empty();
        let entered = field.lost_focus() && ui.input(|it| it.key_pressed(egui::Key::Enter));
        let (mut go, mut cancel) = (entered && ready, false);
        ui.horizontal(|ui| {
            let button = crate::theme::primary("Continuer").only_if(known.is_empty());
            go |= ui.add_enabled(ready, button).clicked();
            cancel = ui.add(crate::theme::link(ui, "Annuler")).clicked();
        });
        if go {
            // Tapée à la main, mais Thunderbird la connaît : autant ne pas faire chercher.
            let typed = form.username.trim();
            let same = known
                .iter()
                .find(|it| it.address.eq_ignore_ascii_case(typed));
            taken = same.map(|it| (*it).clone());
        }
        if let Some(taken) = taken {
            self.take(taken);
        } else if go {
            // Une autre adresse prise puis quittée laisserait ses serveurs.
            *form = AccountForm {
                username: form.username.trim().to_owned(),
                ..AccountForm::new()
            };
            self.entry.address = false;
        } else if cancel {
            self.declaring = None;
        }
    }

    /// Le formulaire du serveur de soumission.
    fn submission(
        &mut self,
        ui: &mut egui::Ui,
        outcome: &mut Outcome,
        names: &crate::names::Names,
    ) {
        let Some(form) = &mut self.submitting else {
            return;
        };
        let known = self.accounts.iter().find(|it| it.id == form.account);

        ui.strong(known.map_or_else(
            || format!("Serveur d'envoi du compte #{}", form.account),
            |it| format!("Serveur d'envoi de {}", names.short(Some(it.id), &it.name)),
        ));
        ui.add_space(6.0);

        if let Some(account) = known
            && let Some(suggestion) = suggested_submission(server_host(&account.server))
        {
            ui.horizontal_wrapped(|ui| {
                ui.weak("Probablement :");
                // **Un bouton, pas un préremplissage.** La valeur n'est écrite que si
                // l'utilisateur la choisit : deviner le serveur d'envoi enverrait le message au
                // mauvais endroit le jour où la déduction est fausse.
                if ui.button(&suggestion).clicked() {
                    form.host.clone_from(&suggestion);
                }
            });
        }

        egui::Grid::new("mailcore-submission-form")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label("Serveur");
                crate::theme::field(
                    ui,
                    egui::TextEdit::singleline(&mut form.host).hint_text("smtp.exemple.fr"),
                )
                .named("Serveur d'envoi")
                .first();
                ui.end_row();

                // **Jamais replié** : le mode de chiffrement n'est pas déduit, il se choisit. Le
                // deviner le rétrograderait sans le dire.
                ui.label("Chiffrement");
                security_choice(ui, &mut form.security);
                ui.end_row();

                ui.label("Port");
                crate::theme::field(
                    ui,
                    egui::TextEdit::singleline(&mut form.port)
                        .hint_text(sending_port(&form.security)),
                )
                .named("Port")
                .on_hover_text("Vide : 465 en TLS, 587 en STARTTLS. Jamais 25.");
                ui.end_row();
            });
        ui.weak("Votre fournisseur donne ces valeurs. Le mot de passe est celui de la réception.");

        ui.add_space(6.0);
        let mut cancel = false;
        ui.horizontal(|ui| {
            let ready = !form.host.trim().is_empty();
            if ui
                .add_enabled(ready, crate::theme::primary("Enregistrer"))
                .on_disabled_hover_text("Un serveur, au minimum.")
                .clicked()
            {
                *outcome = Outcome::Submission(Box::new(form.clone()));
            }
            cancel = ui.button("Annuler").clicked();
        });
        if cancel {
            self.submitting = None;
        }
    }
}

/// Vrai si l'un des réglages avancés n'est pas celui d'usage.
fn is_unusual(form: &AccountForm) -> bool {
    form.auth == "oauth2" || form.security != "tls" || !form.port.trim().is_empty()
}

/// Les serveurs, en une phrase. Vrai quand « Modifier » les demande.
fn told(ui: &mut egui::Ui, form: &AccountForm, known: bool) -> bool {
    let end = |host: &str, security: &str, port: &str| {
        format!("{host} ({}, port {port})", security_label(security))
    };
    let port = reading_port(&form.security);
    let reading = end(&form.host, &form.security, port_label(&form.port, &port));
    let mut said = if known {
        "Serveurs repris de Thunderbird, connexion chiffrée :".to_owned()
    } else {
        "Serveur, connexion chiffrée :".to_owned()
    };
    said.push_str(&format!("\nréception {reading}"));
    if let Some(it) = &form.submission {
        let port = sending_port(&it.security);
        let sending = end(&it.host, &it.security, port_label(&it.port, &port));
        said.push_str(&format!("\nenvoi {sending}"));
    } else if known {
        said.push_str("\nenvoi : à choisir ensuite, sur la ligne du compte");
    }
    let mut asked = false;
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            ui.set_width((ui.available_width() - 90.0).max(0.0));
            ui.weak(said);
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
            asked = ui.add(crate::theme::link(ui, "Modifier")).clicked();
        });
    });
    asked
}

/// Les serveurs, à taper ou à corriger.
fn servers(ui: &mut egui::Ui, form: &mut AccountForm) {
    egui::Grid::new("mailcore-account-form")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("Serveur de réception");
            crate::theme::field(
                ui,
                egui::TextEdit::singleline(&mut form.host).hint_text("imap.exemple.fr"),
            )
            .named("Serveur de réception");
            ui.end_row();

            ui.label("Identifiant");
            crate::theme::field(
                ui,
                egui::TextEdit::singleline(&mut form.username).hint_text("marie@exemple.fr"),
            )
            .named("Identifiant")
            .on_hover_text("L'adresse, ou ce que votre fournisseur vous a donné.");
            ui.end_row();
        });
    let mut without = false;
    if let Some(it) = &form.submission {
        ui.horizontal_wrapped(|ui| {
            let port = sending_port(&it.security);
            ui.label(format!(
                "Envoi, repris de Thunderbird : {} ({}, port {})",
                it.host,
                security_label(&it.security),
                port_label(&it.port, &port)
            ));
            without = ui
                .add(crate::theme::link(ui, "Ne pas le reprendre"))
                .clicked();
        });
    }
    if without {
        form.submission = None;
    }
    let oauth = form.auth == "oauth2";
    // Ce que les réglages repliés valent se lit dans leur titre : rien n'est décidé en
    // cachette.
    let title = format!(
        "Réglages avancés ({}, port {}, {})",
        security_label(&form.security),
        port_label(&form.port, &reading_port(&form.security)),
        if oauth {
            "par le navigateur"
        } else {
            "mot de passe"
        },
    );
    advanced(
        ui,
        "mailcore-account-avance",
        &title,
        is_unusual(form),
        |ui| {
            egui::Grid::new("mailcore-account-avance-grille")
                .num_columns(2)
                .spacing([8.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Chiffrement");
                    // Pas de mode en clair dans la liste : un IMAP non chiffré transporte le mot
                    // de passe sur le réseau, et il n'existe pas de configuration où on
                    // l'accepterait. L'absence est la garantie.
                    security_choice(ui, &mut form.security);
                    ui.end_row();

                    ui.label("Port");
                    crate::theme::field(
                        ui,
                        egui::TextEdit::singleline(&mut form.port)
                            .hint_text(reading_port(&form.security)),
                    )
                    .named("Port");
                    ui.end_row();

                    ui.label("Connexion");
                    ui.horizontal(|ui| {
                        crate::theme::entry_for(
                            ui,
                            &mut form.auth,
                            "password".to_owned(),
                            "mot de passe",
                        );
                        crate::theme::entry_for(
                            ui,
                            &mut form.auth,
                            "oauth2".to_owned(),
                            "par le navigateur (OAuth2)",
                        );
                    });
                    ui.end_row();
                });
        },
    );
}

/// Une section repliée de réglages rares. **Elle s'ouvre d'office quand l'un d'eux n'est pas à sa
/// valeur ordinaire** : un réglage inhabituel ne se cache pas.
fn advanced(
    ui: &mut egui::Ui,
    salt: &str,
    title: &str,
    unusual: bool,
    draw: impl FnOnce(&mut egui::Ui),
) {
    let header = egui::CollapsingHeader::new(title)
        .id_salt(salt)
        .open(unusual.then_some(true));
    crate::theme::fold(ui, header, draw);
}

/// Un compte se nomme comme dans la colonne de gauche, son adresse en dessous. Son serveur, lui, est
/// dans « Plus » — et au survol pour un compte importé, qui n'a pas ce menu.
fn named(ui: &mut egui::Ui, account: &AccountDetail, names: &crate::names::Names) {
    let short = names.short(Some(account.id), &account.name);
    let title = ui.strong(short);
    if account.auth.is_empty() && short != account.name {
        title.on_hover_text(&account.name);
    }
    let own = Some(account.username.as_str()).filter(|it| it.contains('@'));
    if let Some(address) = names.address(account.id).or(own)
        && address != short
    {
        ui.weak(address);
    }
}

/// Ce qu'un compte a de technique, au bas de son menu « Plus ».
fn details(ui: &mut egui::Ui, account: &AccountDetail) {
    ui.weak(format!("Compte n° {}", account.id));
    ui.weak(format!(
        "Réception : {} · {}",
        account.server,
        security_label(&account.security)
    ));
    ui.weak(format!("Identifiant : {}", account.username));
    ui.weak(match (account.auth.as_str(), account.secret) {
        ("oauth2", true) => "Autorisation OAuth2 dans le coffre du système",
        ("oauth2", false) => "Aucune autorisation OAuth2 enregistrée",
        (_, true) => "Mot de passe dans le coffre du système",
        (_, false) => "Aucun mot de passe enregistré",
    });
    ui.weak(match &account.submission {
        Some(server) => format!("Envoi : {server}"),
        None => "Envoi : aucun serveur".to_owned(),
    });
}

/// Le formulaire de consentement d'un compte connu.
fn consent_of(account: &AccountDetail) -> ConsentForm {
    ConsentForm {
        host: server_host(&account.server).to_owned(),
        username: account.username.clone(),
        ..ConsentForm::default()
    }
}

/// Le formulaire d'envoi d'un compte, vide : rien n'y est deviné.
fn submission_of(account: i64) -> SubmissionForm {
    SubmissionForm {
        account,
        host: String::new(),
        port: String::new(),
        security: "starttls".to_owned(),
    }
}

/// Le formulaire d'un compte déjà déclaré, rempli de ce qu'on sait — sauf le secret, qui ne se
/// relit pas. Le port ordinaire reste vide.
fn form_of(account: &AccountDetail) -> AccountForm {
    let port = account.server.split_once(':').map_or("", |(_, port)| port);
    AccountForm {
        host: server_host(&account.server).to_owned(),
        port: if port == reading_port(&account.security) {
            String::new()
        } else {
            port.to_owned()
        },
        username: account.username.clone(),
        security: account.security.clone(),
        auth: account.auth.clone(),
        secret: String::new(),
        submission: None,
    }
}

fn security_choice(ui: &mut egui::Ui, security: &mut String) {
    ui.horizontal(|ui| {
        for value in ["tls", "starttls"] {
            crate::theme::entry_for(ui, security, value.to_owned(), security_label(value));
        }
    });
}

/// Le nom que les fournisseurs écrivent dans leurs pages d'aide.
fn security_label(security: &str) -> &str {
    match security {
        "tls" => "TLS",
        "starttls" => "STARTTLS",
        other => other,
    }
}

/// Le port de réception d'un mode — `Security::default_port`, pour l'affichage seulement.
fn reading_port(security: &str) -> String {
    mailcore::Security::parse(security)
        .map_or_else(|_| String::new(), |it| it.default_port().to_string())
}

/// Le port d'envoi d'un mode — `Security::submission_port`, pour l'affichage seulement.
fn sending_port(security: &str) -> String {
    mailcore::Security::parse(security)
        .map_or_else(|_| String::new(), |it| it.submission_port().to_string())
}

/// Le port tapé, ou celui qui servira.
fn port_label<'a>(typed: &'a str, default: &'a str) -> &'a str {
    let typed = typed.trim();
    if typed.is_empty() { default } else { typed }
}

/// L'hôte seul, dans un `hôte:port`.
fn server_host(server: &str) -> &str {
    server.split_once(':').map_or(server, |(host, _)| host)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_form_never_prints_its_secret() {
        // La règle du projet, et elle a déjà été enfreinte : `#[derive(Debug)]` affichait le
        // mot de passe de `Credential`, des deux côtés.
        let form = AccountForm {
            host: "imap.exemple.fr".to_owned(),
            port: String::new(),
            username: "marie@exemple.fr".to_owned(),
            security: "tls".to_owned(),
            auth: "password".to_owned(),
            secret: "correct-cheval-pile-agrafe".to_owned(),
            submission: None,
        };
        let shown = format!("{form:?}");
        assert!(!shown.contains("correct-cheval-pile-agrafe"));
        assert!(shown.contains("<masqué>"));
        // Le contrôle inverse : le reste est bien affiché, sinon le test passerait sur un
        // `Debug` qui ne dirait rien du tout et ne prouverait pas que le masque est ciblé.
        assert!(shown.contains("imap.exemple.fr"));
        assert!(shown.contains("marie@exemple.fr"));
    }

    #[test]
    fn an_empty_secret_is_not_masked_because_there_is_nothing_to_mask() {
        let form = AccountForm::new();
        let shown = format!("{form:?}");
        assert!(!shown.contains("<masqué>"));
    }

    #[test]
    fn a_request_carrying_a_form_does_not_leak_it_either() {
        // Ce qui compte vraiment : `Request` dérive `Debug`, et une demande qui échoue peut
        // être journalisée. Le masque doit tenir **à travers** l'enveloppe.
        let form = AccountForm {
            secret: "tr0p-secret".to_owned(),
            ..AccountForm::new()
        };
        let request = crate::worker::Request::DeclareAccount(Box::new(form));
        assert!(!format!("{request:?}").contains("tr0p-secret"));
    }

    #[test]
    fn a_consent_form_masks_its_client_secret_but_not_its_client_id() {
        // La distinction est volontaire et mérite d'être verrouillée : l'identifiant client
        // apparaît dans l'URL de consentement, que le navigateur affiche — le masquer serait du
        // théâtre, et ferait croire à un secret de plus à protéger.
        let form = ConsentForm {
            host: "imap.gmail.com".to_owned(),
            username: "marie@exemple.fr".to_owned(),
            client_id: "123-abc.apps.googleusercontent.com".to_owned(),
            client_secret: "GOCSPX-jamais-affiche".to_owned(),
            redirect_port: String::new(),
        };
        let shown = format!("{form:?}");
        assert!(!shown.contains("GOCSPX-jamais-affiche"));
        assert!(shown.contains("<masqué>"));
        assert!(shown.contains("123-abc.apps.googleusercontent.com"));
    }

    #[test]
    fn a_request_carrying_a_consent_form_does_not_leak_it_either() {
        let form = ConsentForm {
            client_secret: "GOCSPX-tr0p-secret".to_owned(),
            ..ConsentForm::default()
        };
        let request = crate::worker::Request::Consent(Box::new(form));
        assert!(!format!("{request:?}").contains("GOCSPX-tr0p-secret"));
    }

    #[test]
    fn the_suggested_submission_host_is_only_a_suggestion_for_hosts_it_recognises() {
        assert_eq!(
            suggested_submission("imap.gmail.com").as_deref(),
            Some("smtp.gmail.com")
        );
        // Et rien pour un hôte qui ne suit pas la convention : une suggestion inventée est
        // pire que pas de suggestion, parce qu'elle a l'air d'un renseignement.
        assert_eq!(suggested_submission("mail.perso.invalid"), None);
        assert_eq!(suggested_submission("courrier.exemple.fr"), None);
    }

    #[test]
    fn the_host_of_a_server_line_drops_its_port() {
        assert_eq!(server_host("imap.gmail.com:993"), "imap.gmail.com");
        assert_eq!(server_host("imap.gmail.com"), "imap.gmail.com");
    }

    // ------------------------------------------------------------------
    // La page dessinée, sans fenêtre.
    //
    // `egui::__run_test_ui` monte un contexte sans police et exécute le code de dessin. C'est
    // ce qui manquait au relevé du matin : la page avait quatre cents lignes de dessin et
    // aucune couverture, alors qu'une panique y serait un plantage sous les yeux de
    // l'utilisateur, dans l'écran qu'il ouvre en premier.
    // ------------------------------------------------------------------

    /// Dessine la page une fois et rend ce qu'elle a demandé.
    fn draw(page: &mut Page) -> Outcome {
        let mut outcome = Outcome::Idle;
        egui::__run_test_ui(|ui| {
            outcome = page.show(ui, &Names::default());
        });
        outcome
    }

    fn an_account() -> AccountDetail {
        AccountDetail {
            id: 1,
            name: "marie@exemple.fr".to_owned(),
            server: "imap.gmail.com:993".to_owned(),
            username: "marie@exemple.fr".to_owned(),
            security: "tls".to_owned(),
            auth: "oauth2".to_owned(),
            secret: true,
            submission: Some("smtp.gmail.com:587 starttls".to_owned()),
            enabled: true,
        }
    }

    #[test]
    fn every_state_of_the_page_draws_without_panicking() {
        // Un état par branche du dessin, y compris ceux qu'on ne voit qu'après un échec.
        let mut states: Vec<Page> = vec![
            Page::default(),
            Page {
                remote: true,
                ..Page::default()
            },
            Page {
                accounts: vec![an_account()],
                ..Page::default()
            },
            Page {
                // Le compte au pire état : en pause, sans secret, sans serveur d'envoi — donc
                // les trois libellés d'alerte et les deux boutons grisés à la fois.
                accounts: vec![AccountDetail {
                    secret: false,
                    enabled: false,
                    submission: None,
                    ..an_account()
                }],
                forgetting: Some(1),
                message: Some("un refus".to_owned()),
                failed: true,
                ..Page::default()
            },
            Page {
                declaring: Some(AccountForm::new()),
                ..Page::default()
            },
            Page {
                // Le formulaire en `oauth2` porte un avertissement de plus.
                declaring: Some(AccountForm {
                    auth: "oauth2".to_owned(),
                    ..AccountForm::new()
                }),
                ..Page::default()
            },
            Page {
                accounts: vec![an_account()],
                submitting: Some(SubmissionForm {
                    account: 1,
                    security: "starttls".to_owned(),
                    ..SubmissionForm::default()
                }),
                ..Page::default()
            },
            Page {
                // Un serveur de soumission demandé pour un compte que la page ne connaît pas :
                // la suggestion n'a alors rien à quoi se raccrocher.
                submitting: Some(SubmissionForm {
                    account: 99,
                    ..SubmissionForm::default()
                }),
                ..Page::default()
            },
            Page {
                consenting: Some(ConsentForm::default()),
                ..Page::default()
            },
            Page {
                consent_url: Some("https://accounts.example/auth?x=1".to_owned()),
                ..Page::default()
            },
            // Le journal ouvert, en embarqué et en distant : deux phrases différentes.
            Page {
                journal: Some("~/AppData/Local/mailcore/journal".into()),
                ..Page::default()
            },
            Page {
                journal: Some("~/AppData/Local/mailcore/journal".into()),
                remote: true,
                ..Page::default()
            },
        ];
        for page in &mut states {
            draw(page);
        }
    }

    #[test]
    fn a_page_that_nobody_clicked_asks_for_nothing() {
        // **La propriété qui compte.** Une page qui rendrait `Declare` sans clic écrirait un
        // compte — et un secret — à chaque image. Le relevé est fait sur tous les états, parce
        // qu'un formulaire ouvert est précisément celui qui porte le bouton dangereux.
        let mut states = [
            Page::default(),
            Page {
                accounts: vec![an_account()],
                declaring: Some(AccountForm::new()),
                submitting: Some(SubmissionForm::default()),
                consenting: Some(ConsentForm::default()),
                forgetting: Some(1),
                ..Page::default()
            },
        ];
        for page in &mut states {
            assert!(
                matches!(draw(page), Outcome::Idle),
                "la page a demandé quelque chose sans qu'on clique"
            );
        }
    }

    #[test]
    fn drawing_the_page_twice_leaves_its_forms_where_they_were() {
        // Le dessin ne décide pas : il relève. Un formulaire qui se refermerait tout seul à la
        // deuxième image ferait disparaître la saisie en cours sous les doigts.
        let mut page = Page {
            declaring: Some(AccountForm {
                host: "imap.gmail.com".to_owned(),
                ..AccountForm::new()
            }),
            consenting: Some(ConsentForm::default()),
            ..Page::default()
        };
        draw(&mut page);
        draw(&mut page);
        assert_eq!(
            page.declaring.as_ref().map(|it| it.host.as_str()),
            Some("imap.gmail.com")
        );
        assert!(page.consenting.is_some());
    }

    // ------------------------------------------------------------------
    // Ce qui est caché reste atteignable.
    // ------------------------------------------------------------------

    use crate::names::Names;
    use crate::settle::tests::{Screen, click_through, settled};

    /// Joue ces clics et rend ce que la page a demandé en chemin.
    fn after(page: &mut Page, path: &[&str]) -> (Outcome, String) {
        after_named(page, &Names::default(), path)
    }

    fn after_named(page: &mut Page, names: &Names, path: &[&str]) -> (Outcome, String) {
        let mut screen = Screen::new();
        let mut asked = Outcome::Idle;
        let mut draw = |ui: &mut egui::Ui| match page.show(ui, names) {
            Outcome::Idle => {}
            other => asked = other,
        };
        click_through(&mut screen, path, &mut draw);
        let said = settled(&mut screen, &mut draw)
            .into_iter()
            .map(|it| it.0 + "\n")
            .collect();
        (asked, said)
    }

    fn with(account: AccountDetail) -> Page {
        Page {
            accounts: vec![account],
            ..Page::default()
        }
    }

    #[test]
    fn a_working_account_shows_its_name_and_no_jargon() {
        let (asked, said) = after(&mut with(an_account()), &[]);
        assert!(matches!(asked, Outcome::Idle));
        for shown in ["marie@exemple.fr", "Synchroniser", "Plus"] {
            assert!(said.contains(shown), "{shown} manque : {said}");
        }
        for hidden in ["imap.gmail.com", "OAuth2", "oauth2", "tls", "Oublier", "#1"] {
            assert!(!said.contains(hidden), "{hidden} : {said}");
        }
    }

    #[test]
    fn every_hidden_gesture_of_an_account_is_reachable() {
        let mut page = with(an_account());
        let (asked, said) = after(&mut page, &["Plus"]);
        assert!(matches!(asked, Outcome::Idle), "ouvrir un menu a agi");
        for detail in [
            "imap.gmail.com:993",
            "TLS",
            "Identifiant : marie@exemple.fr",
            "Autorisation OAuth2",
            "smtp.gmail.com:587",
            "Compte n° 1",
        ] {
            assert!(said.contains(detail), "{detail} manque : {said}");
        }

        let mut page = with(an_account());
        after(&mut page, &["Plus", "Serveur d'envoi…"]);
        assert_eq!(page.submitting.as_ref().map(|it| it.account), Some(1));

        let mut page = with(an_account());
        after(&mut page, &["Autoriser l'accès…"]);
        let form = page.consenting.as_ref().map(|it| it.host.as_str());
        assert_eq!(form, Some("imap.gmail.com"));

        // La question survit à la fermeture du menu, et seul le second clic oublie.
        let mut page = with(an_account());
        let (asked, said) = after(&mut page, &["Plus", "Oublier…"]);
        assert!(matches!(asked, Outcome::Idle), "oublié sans confirmation");
        assert!(said.contains("Oui, oublier"), "{said}");
        let (asked, _) = after(&mut page, &["Oui, oublier"]);
        assert!(matches!(asked, Outcome::Forget(1)), "{asked:?}");

        let (asked, _) = after(&mut with(an_account()), &["Synchroniser"]);
        assert!(matches!(asked, Outcome::Sync(1)), "{asked:?}");

        let mut page = with(an_account());
        after(&mut page, &["＋ Ajouter un compte…"]);
        assert!(page.declaring.is_some());
    }

    fn from_thunderbird(security: Option<&'static str>) -> Known {
        Known::from(maild::config::Mailbox {
            address: "dominique@chorale.invalid".to_owned(),
            username: "dominique@chorale.invalid".to_owned(),
            oauth: false,
            reading: maild::config::Endpoint {
                host: "imap.chorale.invalid".to_owned(),
                port: Some(if security.is_some() { 993 } else { 143 }),
                security,
            },
            sending: Some(maild::config::Endpoint {
                host: "envoi.chorale.invalid".to_owned(),
                port: Some(587),
                security: Some("starttls"),
            }),
        })
    }

    /// Une adresse que Thunderbird connaît ne demande que son mot de passe, et ses serveurs se
    /// lisent avant d'être écrits.
    #[test]
    fn an_address_thunderbird_knows_only_needs_its_password() {
        let mut page = with(an_account());
        let (asked, said) = after(&mut page, &["＋ Ajouter un compte…"]);
        assert!(matches!(asked, Outcome::Adding), "{asked:?}");
        assert!(!said.contains("Thunderbird"), "{said}");
        page.known = vec![from_thunderbird(Some("tls"))];
        let (asked, said) = after(&mut page, &["Reprendre cette adresse"]);
        assert!(matches!(asked, Outcome::Idle));
        for shown in [
            "Mot de passe de dominique@chorale.invalid",
            "réception imap.chorale.invalid (TLS, port 993)",
            "envoi envoi.chorale.invalid (STARTTLS, port 587)",
        ] {
            assert!(said.contains(shown), "{shown} manque : {said}");
        }
        assert!(!page.unsaved(), "rien de tapé");
        page.declaring.as_mut().unwrap().secret = "Fougere".to_owned();
        assert!(page.unsaved());
        // Masqué tant qu'on ne demande pas à le lire.
        assert!(!after(&mut page, &[]).1.contains("Fougere"));
        assert!(
            after(&mut page, &["Montrer le mot de passe"])
                .1
                .contains("Fougere")
        );
        let Outcome::Declare(form) = after(&mut page, &["Ajouter ce compte"]).0 else {
            panic!("rien d'enregistré");
        };
        let sending = form.submission.as_ref().unwrap();
        assert_eq!(
            (sending.host.as_str(), sending.security.as_str()),
            ("envoi.chorale.invalid", "starttls")
        );
        // Et l'envoi se refuse.
        after(&mut page, &["Modifier", "Ne pas le reprendre"]);
        assert_eq!(page.declaring.as_ref().unwrap().submission, None);
        // « Retour » garde l'adresse, pas le mot de passe.
        after(&mut page, &["Retour"]);
        let form = page.declaring.as_ref().unwrap();
        assert_eq!(
            (form.username.as_str(), form.secret.as_str()),
            ("dominique@chorale.invalid", "")
        );

        // En clair là-bas, chiffré ici.
        let clear = from_thunderbird(None).form;
        assert_eq!((clear.security.as_str(), clear.port.as_str()), ("tls", ""));
        // Un compte déjà déclaré ne se propose pas.
        let mut page = with(AccountDetail {
            username: "Dominique@chorale.invalid".to_owned(),
            ..an_account()
        });
        page.known = vec![from_thunderbird(Some("tls"))];
        let (_, said) = after(&mut page, &["＋ Ajouter un compte…"]);
        assert!(!said.contains("Reprendre"), "{said}");
    }

    /// Le mot de passe déjà rangé se dit pour le compte qui en a un, et pour lui seul.
    #[test]
    fn a_stored_password_is_said_only_when_there_is_one() {
        let kept = "Un mot de passe est déjà enregistré";
        for stored in [false, true] {
            let mut page = Page::default();
            after(&mut page, &["＋ Ajouter un compte…"]);
            page.known = vec![Known {
                stored,
                ..from_thunderbird(Some("tls"))
            }];
            let (_, said) = after(&mut page, &["Reprendre cette adresse"]);
            assert!(said.contains("Mot de passe de dominique"), "{said}");
            assert_eq!(said.contains(kept), stored, "{said}");
            assert!(!said.contains("vide s'il"), "{said}");
            // Un autre serveur, c'est un autre mot de passe.
            page.declaring.as_mut().unwrap().host = "ailleurs.invalid".to_owned();
            assert!(!after(&mut page, &[]).1.contains(kept));

            let account = AccountDetail {
                auth: "password".to_owned(),
                enabled: false,
                secret: stored,
                ..an_account()
            };
            let (_, said) = after(&mut with(account), &["Reconnecter…"]);
            assert_eq!(said.contains(kept), stored, "{said}");
        }
        // Une adresse tapée : personne n'a regardé le coffre pour elle.
        let mut page = Page::default();
        after(&mut page, &["＋ Ajouter un compte…"]);
        page.declaring.as_mut().unwrap().username = "paul@exemple.invalid".to_owned();
        let (_, said) = after(&mut page, &["Continuer"]);
        assert!(said.contains("Mot de passe de paul"), "{said}");
        assert!(!said.contains(kept), "{said}");
    }

    /// La liste dit « Atelier », comme la colonne de gauche ; le serveur est dans « Plus ».
    #[test]
    fn an_account_is_named_as_in_the_column() {
        let names = Names::of(
            &[],
            &[mailapi::dto::Account {
                id: 1,
                name: "imap.atelier.invalid".to_owned(),
                address: Some("dominique@atelier.invalid".to_owned()),
                can_send: true,
                enabled: true,
            }],
        );
        let account = AccountDetail {
            name: "imap.atelier.invalid".to_owned(),
            server: "imap.atelier.invalid:993".to_owned(),
            username: "dominique".to_owned(),
            ..an_account()
        };
        let lines = |page: &mut Page, names: &Names, path: &[&str]| -> Vec<String> {
            let said = after_named(page, names, path).1;
            said.lines().map(ToOwned::to_owned).collect()
        };
        let said = lines(&mut with(account.clone()), &names, &[]);
        assert_eq!(said[..2], ["Atelier", "dominique@atelier.invalid"]);
        assert!(!said.iter().any(|it| it.contains("imap.")), "{said:?}");
        let more = lines(&mut with(account.clone()), &names, &["Plus"]);
        assert!(
            more.iter()
                .any(|it| it.contains("imap.atelier.invalid:993"))
        );

        // Importé, sans adresse connue : le nom seul, et pas l'hôte à la place de l'adresse.
        let imported = AccountDetail {
            auth: String::new(),
            username: String::new(),
            ..account
        };
        let column = Names::of(
            &[],
            &[mailapi::dto::Account {
                id: 1,
                name: "imap.atelier.invalid".to_owned(),
                address: None,
                can_send: false,
                enabled: true,
            }],
        );
        let said = lines(&mut with(imported), &column, &[]);
        assert_eq!(said[0], "Atelier");
        assert!(said[1].starts_with("Courrier importé"), "{said:?}");
        // Le contrôle : sans les noms de la colonne, l'hôte revient.
        let said = lines(&mut with(an_account()), &Names::default(), &[]);
        assert_eq!(said[0], "marie@exemple.fr");
        assert_ne!(said[1], "marie@exemple.fr", "l'adresse deux fois");
    }

    /// « mailcore ne sait pas encore demander la toute première » était vrai, et sans issue.
    #[test]
    fn an_account_by_the_browser_says_the_way_out() {
        let mut form = AccountForm::new();
        form.auth = "oauth2".to_owned();
        form.host = "imap.exemple.invalid".to_owned();
        form.username = "paul@exemple.invalid".to_owned();
        let mut page = Page {
            declaring: Some(form),
            ..Page::default()
        };
        let (_, said) = after(&mut page, &[]);
        assert!(said.contains("« Réglages avancés »"), "{said}");
        assert!(said.contains("choisissez « mot de passe »"), "{said}");
        assert!(!said.contains("ne sait pas encore"), "{said}");
    }

    /// Une adresse inconnue demande son serveur, sans rien en deviner.
    #[test]
    fn an_unknown_address_asks_for_its_server() {
        let mut page = Page::default();
        after(&mut page, &["＋ Ajouter un compte…"]);
        assert!(matches!(after(&mut page, &["Continuer"]).0, Outcome::Idle));
        assert!(page.entry.address, "sans adresse, rien n'avance");
        page.declaring.as_mut().unwrap().username = " paul@exemple.fr ".to_owned();
        let (_, said) = after(&mut page, &["Continuer"]);
        assert!(said.contains("Serveur de réception"), "{said}");
        let form = page.declaring.as_ref().unwrap();
        assert_eq!(
            (form.username.as_str(), form.host.as_str()),
            ("paul@exemple.fr", "")
        );
        assert_eq!(form.submission, None);
        // Le champ reste sous la main une fois rempli.
        page.declaring.as_mut().unwrap().host = "imap.exemple.fr".to_owned();
        assert!(after(&mut page, &[]).1.contains("Serveur de réception"));
    }

    #[test]
    fn a_broken_account_says_why_and_shows_the_gesture_that_repairs_it() {
        // Sans autorisation ni serveur d'envoi.
        let broken = AccountDetail {
            secret: false,
            submission: None,
            ..an_account()
        };
        let mut page = with(broken.clone());
        let (_, said) = after(&mut page, &[]);
        assert!(said.contains("L'accès n'est pas autorisé"), "{said}");
        assert!(said.contains("pas de serveur d'envoi"), "{said}");
        // Grisé : cliquer ne lance rien.
        assert!(matches!(
            after(&mut page, &["Synchroniser"]).0,
            Outcome::Idle
        ));
        after(&mut page, &["Autoriser l'accès…"]);
        assert!(page.consenting.is_some());
        let mut page = with(broken);
        after(&mut page, &["Serveur d'envoi…"]);
        assert!(page.submitting.is_some());

        // En pause, sans mot de passe : le formulaire s'ouvre sur ce qu'on sait déjà.
        let mut page = with(AccountDetail {
            auth: "password".to_owned(),
            security: "starttls".to_owned(),
            server: "mail.exemple.fr:1143".to_owned(),
            secret: false,
            enabled: false,
            ..an_account()
        });
        let (_, said) = after(&mut page, &[]);
        assert!(said.contains("En pause"), "{said}");
        assert!(said.contains("Mot de passe manquant"), "{said}");
        let (asked, said) = after(&mut page, &["Reconnecter…"]);
        assert!(matches!(asked, Outcome::Idle));
        let form = page.declaring.as_ref().map(|it| {
            (
                it.host.as_str(),
                it.port.as_str(),
                it.username.as_str(),
                it.security.as_str(),
                it.auth.as_str(),
                it.secret.as_str(),
            )
        });
        assert_eq!(
            form,
            Some((
                "mail.exemple.fr",
                "1143",
                "marie@exemple.fr",
                "starttls",
                "password",
                ""
            ))
        );
        // Un réglage inhabituel ne reste pas replié.
        assert!(said.contains("Chiffrement"), "{said}");
    }

    #[test]
    fn an_imported_account_offers_nothing_the_service_would_refuse() {
        let (_, said) = after(
            &mut with(AccountDetail {
                name: "Local Folders".to_owned(),
                server: "aucun serveur (compte importé)".to_owned(),
                username: String::new(),
                security: String::new(),
                auth: String::new(),
                secret: false,
                submission: None,
                ..an_account()
            }),
            &[],
        );
        assert!(said.contains("Courrier importé"), "{said}");
        assert!(!said.contains("Synchroniser") && !said.contains("Plus"));
    }

    #[test]
    fn the_advanced_settings_are_named_when_closed_and_reachable() {
        let title = "Réglages avancés (TLS, port 993, mot de passe)";
        let mut page = Page {
            declaring: Some(AccountForm::new()),
            ..Page::default()
        };
        let (_, said) = after(&mut page, &[]);
        assert!(said.contains(title), "{said}");
        assert!(!said.contains("Chiffrement"), "{said}");
        after(&mut page, &[title, "STARTTLS"]);
        let (_, said) = after(&mut page, &["par le navigateur (OAuth2)"]);
        let form = page.declaring.as_ref().unwrap();
        assert_eq!(
            (form.security.as_str(), form.auth.as_str()),
            ("starttls", "oauth2")
        );
        // L'avertissement d'OAuth2, hors de la section.
        assert!(said.contains("l'accès a déjà été donné"), "{said}");
        assert!(!said.contains("mail account"), "{said}");

        // Le chiffrement de l'envoi, lui, n'est jamais replié.
        let mut page = Page {
            accounts: vec![an_account()],
            submitting: Some(submission_of(1)),
            ..Page::default()
        };
        let (_, said) = after(&mut page, &["smtp.gmail.com", "TLS"]);
        assert!(said.contains("Chiffrement"), "{said}");
        let form = page.submitting.as_ref().unwrap();
        assert_eq!(
            (form.host.as_str(), form.security.as_str()),
            ("smtp.gmail.com", "tls")
        );

        let mut page = Page {
            consenting: Some(ConsentForm::default()),
            ..Page::default()
        };
        let (_, said) = after(
            &mut page,
            &["Où les trouver chez Google ?", "Réglages avancés"],
        );
        assert!(said.contains("console.cloud.google.com"), "{said}");
        assert!(said.contains("Port de redirection"), "{said}");
    }

    #[test]
    fn the_journal_is_one_click_away_with_its_warning() {
        let mut page = Page {
            journal: Some("~/journal".into()),
            ..Page::default()
        };
        assert!(!after(&mut page, &[]).1.contains("~/journal"));
        let (asked, said) = after(&mut page, &["En cas de problème"]);
        assert!(matches!(asked, Outcome::Idle));
        for expected in ["~/journal", "Copier le chemin", "Relisez-le"] {
            assert!(said.contains(expected), "{expected} manque : {said}");
        }
    }

    #[test]
    fn a_remote_page_says_its_refusal_once_and_keeps_every_other_one() {
        let refusal = format!("{REMOTE_REFUSAL} : c'est son trousseau");
        let mut page = Page {
            remote: true,
            message: Some(refusal.clone()),
            failed: true,
            ..Page::default()
        };
        let (_, said) = after(&mut page, &[]);
        assert!(said.contains("Les comptes se règlent sur"), "{said}");
        assert!(!said.contains(&refusal), "{said}");
        assert!(!said.contains("Aucun compte"), "{said}");
        // La phrase entière du service reste dans la section.
        assert!(
            after(&mut page, &["En cas de problème"])
                .1
                .contains(&refusal)
        );
        page.message = Some("comptes illisibles".to_owned());
        assert!(after(&mut page, &[]).1.contains("comptes illisibles"));
    }

    #[test]
    fn two_accounts_do_not_share_their_menus() {
        let second = AccountDetail {
            id: 2,
            name: "paul@exemple.fr".to_owned(),
            auth: "password".to_owned(),
            ..an_account()
        };
        let mut page = Page {
            accounts: vec![an_account(), second],
            ..Page::default()
        };
        // `settled` échoue sur un identifiant en double. Le premier « Plus » est celui du premier.
        let (_, said) = after(&mut page, &["Plus"]);
        assert!(said.contains("Compte n° 1") && !said.contains("Compte n° 2"));
    }

    #[test]
    fn a_refused_password_is_replaced_without_opening_a_menu() {
        // Rien n'a l'air cassé : le mot de passe est là, et c'est le fournisseur qui le refuse.
        let mut page = with(AccountDetail {
            auth: "password".to_owned(),
            ..an_account()
        });
        let (asked, said) = after(&mut page, &[]);
        assert!(matches!(asked, Outcome::Idle));
        assert!(!said.contains("Autoriser l'accès…"), "{said}");
        after(&mut page, &["Changer le mot de passe…"]);
        let form = page.declaring.as_ref().unwrap();
        assert_eq!(
            (
                form.host.as_str(),
                form.username.as_str(),
                form.secret.as_str()
            ),
            ("imap.gmail.com", "marie@exemple.fr", "")
        );
        // Un compte autorisé par le navigateur n'a pas de mot de passe à changer.
        let (_, said) = after(&mut with(an_account()), &[]);
        assert!(!said.contains("Changer le mot de passe"), "{said}");
        // En pause mais autorisé : les deux gestes, et « Reconnecter… » le réactive.
        let mut page = with(AccountDetail {
            enabled: false,
            ..an_account()
        });
        after(&mut page, &["Reconnecter…"]);
        assert!(page.declaring.is_some());
    }

    #[test]
    fn a_form_is_unsaved_once_something_was_typed_in_it() {
        let mut page = with(an_account());
        assert!(!page.unsaved());
        for path in [
            &["＋ Ajouter un compte…"][..],
            &["Plus", "Serveur d'envoi…"],
            &["Autoriser l'accès…"],
        ] {
            let mut page = with(an_account());
            after(&mut page, path);
            assert!(!page.unsaved(), "{path:?} : ouvert, rien de tapé");
        }
        page.declaring = Some(form_of(&an_account()));
        assert!(!page.unsaved());
        page.declaring.as_mut().unwrap().secret = "x".to_owned();
        assert!(page.unsaved());
        page.declaring = None;
        page.submitting = Some(submission_of(1));
        page.submitting.as_mut().unwrap().host = "smtp.exemple.fr".to_owned();
        assert!(page.unsaved());
        page.submitting = None;
        page.consenting = Some(consent_of(&an_account()));
        page.consenting.as_mut().unwrap().client_id = "1".to_owned();
        assert!(page.unsaved());
    }

    #[test]
    fn every_gesture_of_the_accounts_answers_the_mouse() {
        let paused = || AccountDetail {
            secret: false,
            enabled: false,
            submission: None,
            ..an_account()
        };
        let listed = || with(an_account());
        let known = || Known {
            address: "marie@exemple.invalid".to_owned(),
            form: AccountForm {
                host: "imap.exemple.invalid".to_owned(),
                username: "marie@exemple.invalid".to_owned(),
                submission: Some(SubmissionForm {
                    host: "smtp.exemple.invalid".to_owned(),
                    security: "tls".to_owned(),
                    ..SubmissionForm::default()
                }),
                ..AccountForm::new()
            },
            stored: false,
        };
        type State<'a> = (&'a str, &'a [&'a str], &'a dyn Fn() -> Page);
        let states: [State; 13] = [
            ("comptes", &[], &listed),
            ("comptes, menu", &["Plus"], &listed),
            ("compte en pause", &[], &|| with(paused())),
            ("compte à mot de passe", &[], &|| {
                with(AccountDetail {
                    auth: "password".to_owned(),
                    ..an_account()
                })
            }),
            ("adresse connue", &[], &|| {
                let mut page = Page::default();
                page.stage_new(known(), false);
                page
            }),
            ("mot de passe", &[], &|| {
                let mut page = Page::default();
                page.stage_new(known(), true);
                page
            }),
            ("serveurs", &[], &|| {
                let mut page = Page::default();
                page.stage_new(known(), true);
                page.entry.servers = true;
                page
            }),
            (
                "réglages avancés",
                &["Réglages avancés (TLS, port 993, mot de passe)"],
                &|| {
                    let mut page = Page::default();
                    page.stage_new(known(), true);
                    page.entry.servers = true;
                    page
                },
            ),
            ("autorisation prête", &[], &|| Page {
                consenting: Some(ConsentForm {
                    client_id: "x".to_owned(),
                    ..ConsentForm::default()
                }),
                ..listed()
            }),
            ("oublier", &[], &|| Page {
                forgetting: Some(1),
                message: Some("un refus".to_owned()),
                failed: true,
                ..listed()
            }),
            ("nouveau compte", &[], &|| Page {
                declaring: Some(AccountForm::new()),
                ..Page::default()
            }),
            ("serveur d'envoi", &[], &|| Page {
                submitting: Some(SubmissionForm {
                    account: 1,
                    security: "starttls".to_owned(),
                    ..SubmissionForm::default()
                }),
                ..listed()
            }),
            ("autorisation", &[], &|| Page {
                consenting: Some(ConsentForm::default()),
                ..listed()
            }),
        ];
        for (name, path, page) in states {
            crate::feedback::check(name, path, || {
                let mut page = page();
                move |ui: &mut egui::Ui| {
                    page.show(ui, &Names::default());
                }
            });
        }
    }
}
