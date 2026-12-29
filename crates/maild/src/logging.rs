//! Ce que tout programme livré pose sur son journal. La règle est `mailcore::journal`, que la commande
//! `mail` pose aussi.

use tracing::{Metadata, Subscriber};
use tracing_subscriber::filter::FilterFn;
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;

/// La barrière. [`start`] la pose **en dernier** sur l'abonné : elle vaut alors pour toutes ses sorties.
#[must_use]
pub fn barrier() -> FilterFn {
    FilterFn::new(mailcore::journal::admits as fn(&Metadata<'_>) -> bool)
}

/// Monte le journal du processus, barrière et paniques réduites comprises.
///
/// **Le démon et la coquille passent tous deux par ici** : posées par chacun, l'une des deux pouvait
/// disparaître d'un programme sans qu'aucun essai ne tombe.
pub fn start(subscriber: impl Subscriber + for<'a> LookupSpan<'a> + Send + Sync + 'static) {
    subscriber.with(barrier()).init();
    crate::panics::install();
    tracing::debug!("journal monté : barrière et paniques réduites posées");
}
