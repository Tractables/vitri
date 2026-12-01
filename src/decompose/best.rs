//! Keeping the best of several candidates.
//!
//! Every construction that builds more than one vtree and returns one picks
//! with [`choose`]: each candidate comes with a [`Price`], and a [`Rule`] says
//! how prices decide. Most constructions take the lowest, with a tie going to
//! whichever candidate was offered first. The rule is written once here because
//! two of those constructions build the SAME candidates in the same order — a
//! tie broken the other way in one of them would silently return a different
//! tree than the other for the same formula.
//!
//! Candidates are offered one at a time rather than collected: the expensive
//! ones are whole vtrees, and a construction that keeps one keeps exactly one.

/// What a candidate is judged by against the one it would replace.
pub(crate) trait Price {
    /// Whether a candidate at this price replaces one at `held`.
    fn clears(&self, held: &Self) -> bool;
}

/// A key clears another when it is strictly below it, so the earliest of
/// equally-keyed candidates stays.
///
/// When a NaN leaves the two keys unordered, the key clears the other only if
/// it orders against itself: a key holding a NaN never clears another, and a
/// first candidate under one gives way to the next whose key holds none.
impl<K: PartialOrd> Price for K {
    fn clears(&self, held: &Self) -> bool {
        match self.partial_cmp(held) {
            Some(order) => order.is_lt(),
            None => self.partial_cmp(self).is_some(),
        }
    }
}

/// How [`choose`] picks among candidates offered in order.
pub(crate) enum Rule<'a, P> {
    /// Each candidate that clears the one held replaces it. With keys this is
    /// the first of the lowest.
    Lowest,
    /// The first candidate that clears `bar`, which stays where it is; none
    /// when no candidate does.
    FirstToClear(&'a P),
}

/// The candidate `rule` picks among `offers`, with its price, or `None` when
/// it picks none.
pub(crate) fn choose<T, P: Price>(
    offers: impl IntoIterator<Item = (T, P)>,
    rule: Rule<'_, P>,
) -> Option<(T, P)> {
    let mut offers = offers.into_iter();
    match rule {
        Rule::Lowest => {
            let mut best = BestBy::new();
            for (item, price) in offers {
                best.offer(item, price);
            }
            best.into_best()
        }
        Rule::FirstToClear(bar) => offers.find(|(_, price)| price.clears(bar)),
    }
}

/// [`Rule::Lowest`] as a running fold, for a construction that builds its
/// candidates one at a time and may stop between them.
pub(crate) struct BestBy<T, P> {
    best: Option<(T, P)>,
}

impl<T, P: Price> BestBy<T, P> {
    /// An accumulator holding no candidate yet.
    pub(crate) fn new() -> Self {
        BestBy { best: None }
    }

    /// Offer a candidate at `price`, kept when it [`clears`](Price::clears)
    /// the one held.
    pub(crate) fn offer(&mut self, item: T, price: P) {
        if self
            .best
            .as_ref()
            .is_none_or(|(_, held)| price.clears(held))
        {
            self.best = Some((item, price));
        }
    }

    /// Whether anything has been offered yet. A sweep that may abandon itself
    /// asks this so it never stops before it holds a candidate.
    pub(crate) fn has_candidate(&self) -> bool {
        self.best.is_some()
    }

    /// The winning candidate and its price, or `None` if nothing was offered.
    pub(crate) fn into_best(self) -> Option<(T, P)> {
        self.best
    }
}

#[cfg(test)]
mod tests;
