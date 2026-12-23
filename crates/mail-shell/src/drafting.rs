//! Ce qui est en route pour la fenêtre de rédaction : des pièces, un envoi, un enregistrement.
//!
//! ## Pourquoi chaque fenêtre a un numéro
//!
//! Les réponses du service arrivent après coup, et la fenêtre a pu changer entre-temps. Sans numéro,
//! elles allaient à **la fenêtre ouverte**, quelle qu'elle soit :
//!
//! - une pièce déposée pour un message se joignait au suivant — donc partait chez quelqu'un d'autre ;
//! - l'identifiant d'un brouillon rangé parce qu'on en ouvrait un second revenait au second, dont
//!   l'enregistrement **écrasait le premier** ;
//! - un envoi confirmé fermait le message qu'on avait commencé depuis.
//!
//! Avec un store local, la fenêtre de tir était d'une image. Avec un démon distant, c'est la durée
//! d'un téléversement.

use crate::worker::Compose;

/// La fenêtre ouverte, **si c'est elle que la réponse désigne**.
pub fn addressed(open: &mut Option<Compose>, window: u64) -> Option<&mut Compose> {
    open.as_mut().filter(|it| it.window == window)
}

/// L'état, sans rien qui dessine : il se teste sans fenêtre.
#[derive(Debug, Default)]
pub struct InFlight {
    last: u64,
    /// La fenêtre de chaque pièce demandée et pas encore revenue.
    attaching: Vec<u64>,
    /// L'envoi en vol : sa fenêtre, et le brouillon qu'elle avait alors.
    sending: Option<(u64, Option<i64>)>,
    /// Les brouillons de ce message rangés **pendant** son envoi, qui a son propre fil : la réponse
    /// de l'enregistrement peut arriver la première.
    kept: Vec<i64>,
    /// Les fenêtres dont le message est en file.
    queued: Vec<u64>,
    /// Les annulations d'envoi demandées et pas encore tranchées.
    cancelling: usize,
    /// La fenêtre de chaque enregistrement demandé et pas encore confirmé.
    saving: Vec<u64>,
}

impl InFlight {
    /// Numérote une nouvelle fenêtre. Jamais zéro, qui est la valeur d'une fenêtre sans numéro.
    pub fn open(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    /// Une pièce est demandée pour cette fenêtre.
    pub fn attach(&mut self, window: u64) {
        self.attaching.push(window);
    }

    /// Une pièce est revenue, rangée ou refusée.
    pub fn attached(&mut self, window: u64) {
        if let Some(index) = self.attaching.iter().position(|it| *it == window) {
            self.attaching.swap_remove(index);
        }
    }

    /// Combien de pièces cette fenêtre attend. **Tant qu'il y en a, elle n'envoie pas.**
    #[must_use]
    pub fn awaited(&self, window: u64) -> usize {
        self.attaching.iter().filter(|it| **it == window).count()
    }

    /// Un envoi part de cette fenêtre.
    pub fn send(&mut self, window: u64, draft: Option<i64>) {
        self.sending = Some((window, draft));
        self.kept.clear();
    }

    /// Vrai pendant qu'un envoi est en vol, d'où qu'il parte.
    #[must_use]
    pub fn is_sending(&self) -> bool {
        self.sending.is_some()
    }

    /// Vrai pendant que le message de cette fenêtre part.
    #[must_use]
    pub fn sends(&self, window: u64) -> bool {
        self.sending.is_some_and(|(it, _)| it == window)
    }

    /// L'envoi en vol est en file. Rend sa fenêtre, et le brouillon qu'elle avait.
    pub fn sent(&mut self) -> Option<(u64, Option<i64>)> {
        let sent = self.sending.take();
        self.queued.extend(sent.map(|(window, _)| window));
        sent
    }

    /// Un brouillon est rangé pour cette fenêtre. Retenu si son message part : il devra disparaître
    /// avec lui.
    pub fn keep(&mut self, window: u64, draft: Option<i64>) {
        if self.sends(window) {
            self.kept.extend(draft);
        }
    }

    /// Les brouillons retenus par [`InFlight::keep`], une fois l'envoi en file.
    pub fn take_kept(&mut self) -> Vec<i64> {
        std::mem::take(&mut self.kept)
    }

    /// Vrai si ce brouillon est celui du message qui part : il disparaîtra avec lui.
    #[must_use]
    pub fn holds(&self, draft: i64) -> bool {
        let sent = self.sending.is_some_and(|(_, it)| it == Some(draft));
        sent || self.kept.contains(&draft)
    }

    /// L'envoi en vol n'a pas abouti : ses brouillons sont ce qui sauve la frappe.
    pub fn refused(&mut self) {
        self.sending = None;
        self.kept.clear();
    }

    /// Le message de cette fenêtre part se ranger dans les brouillons.
    pub fn save(&mut self, window: u64) {
        self.saving.push(window);
    }

    /// Il est rangé, ou refusé.
    pub fn saved(&mut self, window: u64) {
        if let Some(index) = self.saving.iter().position(|it| *it == window) {
            self.saving.swap_remove(index);
        }
    }

    /// Combien de messages se rangent encore. **Tant qu'il y en a, l'application ne se ferme pas.**
    #[must_use]
    pub fn saving(&self) -> usize {
        self.saving.len()
    }

    /// Une annulation est demandée.
    pub fn cancel(&mut self) {
        self.cancelling += 1;
    }

    /// Une annulation est tranchée, ou a échoué.
    pub fn cancelled(&mut self) {
        self.cancelling = self.cancelling.saturating_sub(1);
    }

    /// Vrai tant qu'on ne sait pas si un envoi est annulé.
    #[must_use]
    pub fn is_cancelling(&self) -> bool {
        self.cancelling > 0
    }

    /// Vrai si le message de cette fenêtre est en file : un brouillon enregistré entre-temps n'a
    /// plus de raison d'être.
    #[must_use]
    pub fn was_sent(&self, window: u64) -> bool {
        self.queued.contains(&window)
    }
}

#[cfg(test)]
mod tests {
    use super::{Compose, InFlight, addressed};

    #[test]
    fn a_reply_never_reaches_the_window_opened_since() {
        // Le premier message vient d'être rangé, le second est ouvert, et la réponse arrive.
        let mut flight = InFlight::default();
        let (first, second) = (flight.open(), flight.open());
        let mut open = Some(Compose {
            window: second,
            ..Compose::default()
        });
        assert!(addressed(&mut open, first).is_none());
        assert!(addressed(&mut open, second).is_some());
        assert!(addressed(&mut None, first).is_none());
    }

    #[test]
    fn a_window_waits_for_its_own_attachments_and_for_no_other() {
        let mut flight = InFlight::default();
        let (first, second) = (flight.open(), flight.open());
        assert_ne!(first, second);
        flight.attach(first);
        flight.attach(first);
        assert_eq!((flight.awaited(first), flight.awaited(second)), (2, 0));
        // Une réponse par pièce, et une seule est décomptée.
        flight.attached(first);
        assert_eq!(flight.awaited(first), 1);
        // La pièce d'une autre fenêtre ne libère pas celle-ci.
        flight.attached(second);
        assert_eq!(flight.awaited(first), 1);
        flight.attached(first);
        assert_eq!(flight.awaited(first), 0);
    }

    #[test]
    fn only_a_queued_message_makes_its_draft_useless() {
        let mut flight = InFlight::default();
        let window = flight.open();
        flight.send(window, Some(7));
        assert!(flight.is_sending());
        // Un refus : le brouillon est ce qui sauve la frappe.
        flight.refused();
        assert!(!flight.is_sending() && !flight.was_sent(window));
        // Une confirmation sans envoi en vol ne désigne personne.
        assert_eq!(flight.sent(), None);

        flight.send(window, Some(7));
        assert_eq!(flight.sent(), Some((window, Some(7))));
        assert!(flight.was_sent(window) && !flight.is_sending());
        assert!(!flight.was_sent(window + 1));
    }
}
