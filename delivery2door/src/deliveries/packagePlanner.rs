use crate::crawlers::crawler::Product;
use crate::crawlers::deliveryWindow::DeliveryWindow;
use crate::deliveries::announcementStore::{AnnouncementState, DeliveryAnnouncement, PackageProduct};

use chrono::{DateTime, Local};

/*
Package planner
---------------

Decides what one block of a mail means for the packages of an order - without any I/O, so every rule
of the package lifecycle can be tested on its own. The reconciler executes the result.

Amazon splits an order into packages, and splits them again after the order confirmation: four
products announced for Friday may arrive as three on Thursday and one later. So the *latest* block is
the truth for its products:

* An announced block updates the package it shares the most products with. Products of that package
  missing from the block are split off into a new package, which keeps the old window. Products of the
  block that sit in other packages move over; a package left empty is closed.
* A delivered block marks its products delivered. A package whose products are all delivered is done,
  and its rule deleted.

Package numbers are never reused, and the rules are named "{order}" while the order has one package,
"{order} (N)" as soon as it has more.
*/

/// What has to happen in the doorbell service for a planned change.
#[derive(Debug, Clone, PartialEq)]
pub enum RuleAction {
    /// Create a rule for the package's window - a new package, a split, a retry after the doorbell
    /// was unreachable, or a late package brought back.
    Create { packageNo: u32 },
    /// Move the package's rule to its new window. `revive` is set for a package whose window had
    /// passed: its rule may be gone, which then means "create one", not "the delivery is over".
    Move {
        packageNo: u32,
        ruleId: i64,
        previousWindow: DeliveryWindow,
        revive: bool,
    },
    /// Rename the rule only: the order got a second package, so the first one is "(1)" now. The
    /// package is part of the plan's packages, unchanged.
    Rename { packageNo: u32, ruleId: i64 },
    /// Delete the rule. `delivered` is false for a package whose products all moved elsewhere.
    Delete { packageNo: u32, ruleId: i64, delivered: bool },
}

/// The packages that change, in their new state, and what to do in the doorbell service.
#[derive(Debug, Default)]
pub struct PackagePlan {
    pub packages: Vec<DeliveryAnnouncement>,
    pub actions: Vec<RuleAction>,
}

/// Where a block came from, for new packages.
pub struct BlockOrigin<'a> {
    pub sourceName: &'a str,
    pub crawlerName: &'a str,
}

/// What an announced block (one package, with its window) means for the order's packages.
///
/// `packages` are all packages of the order as stored; `sentAt` is when the mail was written, `now`
/// when the block is processed - which decides whether a window is still ahead.
pub fn planAnnouncement(
    packages: &[DeliveryAnnouncement],
    deliveryId: &str,
    products: &[Product],
    window: &DeliveryWindow,
    origin: &BlockOrigin<'_>,
    sentAt: DateTime<Local>,
    now: DateTime<Local>,
) -> PackagePlan {
    let mut plan = Planning::new(packages);

    // Delivered is final: a product that arrived is not announced again by an old mail read again.
    let deliveredTitles: Vec<&str> =
        packages.iter().flat_map(|p| p.products.iter()).filter(|p| p.delivered).map(|p| p.title.as_str()).collect();
    let products: Vec<Product> = products.iter().filter(|p| !deliveredTitles.contains(&p.title.as_str())).cloned().collect();
    if products.is_empty() {
        return plan.finish();
    }
    let titles: Vec<&str> = products.iter().map(|p| p.title.as_str()).collect();

    // A newer mail already said where these products are: an older one read again changes nothing.
    let newestKnown = plan
        .current
        .iter()
        .filter(|p| isOpen(p) && p.products.iter().any(|product| titles.contains(&product.title.as_str())))
        .map(|p| p.announcedAt)
        .max();
    if newestKnown.is_some_and(|newest| sentAt < newest) {
        return plan.finish();
    }

    // The open package with the most products in common, lowest number on a tie.
    let best = plan
        .current
        .iter()
        .filter(|p| isOpen(p))
        .map(|p| {
            (
                p.packageNo,
                p.products.iter().filter(|product| titles.contains(&product.title.as_str())).count(),
            )
        })
        .filter(|(_, overlap)| *overlap > 0)
        .max_by(|left, right| left.1.cmp(&right.1).then(right.0.cmp(&left.0)))
        .map(|(packageNo, _)| packageNo);

    let Some(bestNo) = best else {
        // Nothing of this block is known yet: a package of its own.
        let package = plan.newPackage(
            deliveryId,
            origin,
            window.clone(),
            toPackageProducts(&products),
            AnnouncementState::Active,
            sentAt,
            now,
        );
        if window.to > now {
            plan.actions.push(RuleAction::Create { packageNo: package });
        }
        return plan.finish();
    };

    // Products of the block that sit in other open packages move over.
    for other in plan.openNumbers().into_iter().filter(|no| *no != bestNo) {
        let package = plan.get(other);
        let remaining: Vec<PackageProduct> = package.products.iter().filter(|p| !titles.contains(&p.title.as_str())).cloned().collect();
        if remaining.len() == package.products.len() {
            continue;
        }
        let mut changed = package.clone();
        changed.products = remaining;
        changed.lastUpdated = now;
        if changed.products.is_empty() {
            changed.state = AnnouncementState::Done;
            if let Some(ruleId) = changed.ruleId.take() {
                plan.actions.push(RuleAction::Delete {
                    packageNo: other,
                    ruleId,
                    delivered: false,
                });
            }
        }
        plan.put(changed);
    }

    // Products of the best package that are not in the block are on their way separately: they keep
    // the old window in a package of their own. Delivered ones stay where they are.
    let best = plan.get(bestNo).clone();
    let (stay, leave): (Vec<PackageProduct>, Vec<PackageProduct>) =
        best.products.iter().cloned().partition(|p| p.delivered || titles.contains(&p.title.as_str()));
    if !leave.is_empty() {
        let split = plan.newPackage(deliveryId, origin, best.window.clone(), leave, best.state, best.announcedAt, now);
        if best.state == AnnouncementState::Active && best.window.to > now {
            plan.actions.push(RuleAction::Create { packageNo: split });
        }
    }

    // The best package now holds exactly the block's products, plus what was delivered already.
    let mut updated = best.clone();
    let delivered: Vec<PackageProduct> = stay.into_iter().filter(|p| p.delivered && !titles.contains(&p.title.as_str())).collect();
    updated.products = toPackageProducts(&products);
    for product in &mut updated.products {
        product.delivered = best.products.iter().any(|old| old.title == product.title && old.delivered);
    }
    updated.products.extend(delivered);
    updated.lastUpdated = now;
    updated.announcedAt = sentAt;

    match best.state {
        // Late: brought back only by a window still ahead - an old mail read again must not.
        AnnouncementState::Expired if window.to > now => {
            updated.state = AnnouncementState::Active;
            updated.window = window.clone();
            match best.ruleId {
                Some(ruleId) => plan.actions.push(RuleAction::Move {
                    packageNo: bestNo,
                    ruleId,
                    previousWindow: best.window.clone(),
                    revive: true,
                }),
                None => plan.actions.push(RuleAction::Create { packageNo: bestNo }),
            }
        }
        AnnouncementState::Active => {
            updated.window = window.clone();
            match best.ruleId {
                // The doorbell service could not be reached last time.
                None => plan.actions.push(RuleAction::Create { packageNo: bestNo }),
                Some(ruleId) if best.window != *window => plan.actions.push(RuleAction::Move {
                    packageNo: bestNo,
                    ruleId,
                    previousWindow: best.window.clone(),
                    revive: false,
                }),
                Some(_) => {}
            }
        }
        _ => {}
    }
    plan.put(updated);
    plan.finish()
}

/// What a delivered block means for the order's packages.
pub fn planDelivery(
    packages: &[DeliveryAnnouncement],
    deliveryId: &str,
    products: &[Product],
    origin: &BlockOrigin<'_>,
    sentAt: DateTime<Local>,
    now: DateTime<Local>,
) -> PackagePlan {
    let mut plan = Planning::new(packages);
    let mut unknown: Vec<PackageProduct> = Vec::new();

    for product in products {
        // The open package that still waits for this product, lowest number first.
        let holder = plan
            .current
            .iter()
            .filter(|p| isOpen(p))
            .find(|p| p.products.iter().any(|candidate| candidate.title == product.title && !candidate.delivered))
            .map(|p| p.packageNo);
        let Some(packageNo) = holder else {
            unknown.push(PackageProduct {
                title: product.title.clone(),
                quantity: product.quantity,
                delivered: true,
            });
            continue;
        };
        let mut changed = plan.get(packageNo).clone();
        for candidate in changed.products.iter_mut().filter(|c| c.title == product.title) {
            candidate.delivered = true;
        }
        changed.lastUpdated = now;
        plan.put(changed);
    }

    // Every product delivered: the package is done and the door does not have to open for it again.
    for packageNo in plan.changedNumbers() {
        let package = plan.get(packageNo);
        if !package.products.iter().all(|p| p.delivered) {
            continue;
        }
        let mut done = package.clone();
        done.state = AnnouncementState::Delivered;
        if let Some(ruleId) = done.ruleId.take() {
            plan.actions.push(RuleAction::Delete {
                packageNo,
                ruleId,
                delivered: true,
            });
        }
        plan.put(done);
    }

    // Delivered before any announcement was read: remembered as delivered, so an older mail read
    // later cannot create a rule for these products.
    if !unknown.is_empty() {
        let instant = DeliveryWindow { from: sentAt, to: sentAt };
        plan.newPackage(deliveryId, origin, instant, unknown, AnnouncementState::Delivered, sentAt, now);
    }
    plan.finish()
}

/// Rule name of a package: "{order}" while the order has one package, "{order} (N)" with more.
pub fn packageLabel(deliveryId: &str, packageNo: u32, packageCount: usize) -> String {
    if packageCount > 1 {
        format!("{} ({})", deliveryId, packageNo)
    } else {
        deliveryId.to_string()
    }
}

/// A package that can still change: announced and not over for good.
fn isOpen(package: &DeliveryAnnouncement) -> bool {
    matches!(package.state, AnnouncementState::Active | AnnouncementState::Expired)
}

fn toPackageProducts(products: &[Product]) -> Vec<PackageProduct> {
    products
        .iter()
        .map(|p| PackageProduct {
            title: p.title.clone(),
            quantity: p.quantity,
            delivered: false,
        })
        .collect()
}

/// The packages of one order while a plan is made: the stored ones, overlaid by the changes.
struct Planning {
    current: Vec<DeliveryAnnouncement>,
    originalCount: usize,
    changed: Vec<u32>,
    actions: Vec<RuleAction>,
}

impl Planning {
    fn new(packages: &[DeliveryAnnouncement]) -> Self {
        Planning {
            current: packages.to_vec(),
            originalCount: packages.len(),
            changed: Vec::new(),
            actions: Vec::new(),
        }
    }

    fn get(&self, packageNo: u32) -> &DeliveryAnnouncement {
        // Only called with numbers taken from `current`.
        self.current.iter().find(|p| p.packageNo == packageNo).expect("planned package exists")
    }

    fn put(&mut self, package: DeliveryAnnouncement) {
        let packageNo = package.packageNo;
        match self.current.iter_mut().find(|p| p.packageNo == packageNo) {
            Some(slot) => *slot = package,
            None => self.current.push(package),
        }
        if !self.changed.contains(&packageNo) {
            self.changed.push(packageNo);
        }
    }

    fn openNumbers(&self) -> Vec<u32> {
        self.current.iter().filter(|p| isOpen(p)).map(|p| p.packageNo).collect()
    }

    fn changedNumbers(&self) -> Vec<u32> {
        self.changed.clone()
    }

    /// Adds a package with the next free number and returns that number.
    #[allow(clippy::too_many_arguments)]
    fn newPackage(
        &mut self,
        deliveryId: &str,
        origin: &BlockOrigin<'_>,
        window: DeliveryWindow,
        products: Vec<PackageProduct>,
        state: AnnouncementState,
        announcedAt: DateTime<Local>,
        now: DateTime<Local>,
    ) -> u32 {
        let packageNo = self.current.iter().map(|p| p.packageNo).max().unwrap_or(0) + 1;
        self.put(DeliveryAnnouncement {
            deliveryId: deliveryId.to_string(),
            packageNo,
            sourceName: origin.sourceName.to_string(),
            crawlerName: origin.crawlerName.to_string(),
            ruleId: None,
            window,
            state,
            products,
            firstSeen: now,
            lastUpdated: now,
            announcedAt,
        });
        packageNo
    }

    /// The changed packages in number order, and the renames the new package count requires.
    fn finish(mut self) -> PackagePlan {
        // The first package was named without a number; with a second one it becomes "(1)". Only a
        // rule that is not touched anyway needs a call of its own - a move sends the new name, too.
        if self.originalCount == 1 && self.current.len() > 1 {
            let first = &self.current[0];
            let touched = self.actions.iter().any(|action| match action {
                RuleAction::Create { packageNo }
                | RuleAction::Move { packageNo, .. }
                | RuleAction::Rename { packageNo, .. }
                | RuleAction::Delete { packageNo, .. } => *packageNo == first.packageNo,
            });
            if let (false, AnnouncementState::Active, Some(ruleId)) = (touched, first.state, first.ruleId) {
                let packageNo = first.packageNo;
                self.actions.push(RuleAction::Rename { packageNo, ruleId });
                // Part of the plan, so the reconciler finds it - and can store what the rename found out.
                if !self.changed.contains(&packageNo) {
                    self.changed.push(packageNo);
                }
            }
        }

        let mut packages: Vec<DeliveryAnnouncement> = self.current.into_iter().filter(|p| self.changed.contains(&p.packageNo)).collect();
        packages.sort_by_key(|p| p.packageNo);
        PackagePlan {
            packages,
            actions: self.actions,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDate, TimeZone};

    const ORDER: &str = "302-1111111-1111111";

    fn localTime(month: u32, day: u32, hour: u32) -> DateTime<Local> {
        let naive = NaiveDate::from_ymd_opt(2026, month, day).unwrap().and_hms_opt(hour, 0, 0).unwrap();
        Local.from_local_datetime(&naive).earliest().unwrap()
    }

    fn fullDay(month: u32, day: u32) -> DeliveryWindow {
        DeliveryWindow {
            from: localTime(month, day, 8),
            to: localTime(month, day, 20),
        }
    }

    fn products(titles: &[&str]) -> Vec<Product> {
        titles
            .iter()
            .map(|title| Product {
                title: title.to_string(),
                quantity: 1,
            })
            .collect()
    }

    fn origin() -> BlockOrigin<'static> {
        BlockOrigin {
            sourceName: "mail",
            crawlerName: "amazon-mail",
        }
    }

    /// The order's packages as the store holds them, with what the reconciler does to them: it
    /// stores the planned packages, and gives every created rule the next id.
    struct Order {
        packages: Vec<DeliveryAnnouncement>,
        nextRuleId: i64,
    }

    impl Order {
        fn new() -> Self {
            Order {
                packages: Vec::new(),
                nextRuleId: 100,
            }
        }

        fn apply(&mut self, plan: PackagePlan) -> Vec<RuleAction> {
            for package in plan.packages {
                match self.packages.iter_mut().find(|p| p.packageNo == package.packageNo) {
                    Some(slot) => *slot = package,
                    None => self.packages.push(package),
                }
            }
            for action in &plan.actions {
                if let RuleAction::Create { packageNo } = action {
                    let ruleId = self.nextRuleId;
                    self.nextRuleId += 1;
                    self.package(*packageNo).ruleId = Some(ruleId);
                }
            }
            self.packages.sort_by_key(|p| p.packageNo);
            plan.actions
        }

        fn announce(&mut self, titles: &[&str], window: DeliveryWindow, sentAt: DateTime<Local>) -> Vec<RuleAction> {
            let plan = planAnnouncement(&self.packages, ORDER, &products(titles), &window, &origin(), sentAt, sentAt);
            self.apply(plan)
        }

        fn deliver(&mut self, titles: &[&str], sentAt: DateTime<Local>) -> Vec<RuleAction> {
            let plan = planDelivery(&self.packages, ORDER, &products(titles), &origin(), sentAt, sentAt);
            self.apply(plan)
        }

        /// What `closePassedDeliveries` does to a package with products.
        fn expirePassed(&mut self, now: DateTime<Local>) {
            for package in &mut self.packages {
                if package.state == AnnouncementState::Active && package.window.to <= now {
                    package.state = AnnouncementState::Expired;
                }
            }
        }

        fn package(&mut self, packageNo: u32) -> &mut DeliveryAnnouncement {
            self.packages.iter_mut().find(|p| p.packageNo == packageNo).unwrap()
        }

        fn titles(&mut self, packageNo: u32) -> Vec<String> {
            self.package(packageNo).products.iter().map(|p| p.title.clone()).collect()
        }

        fn activeRules(&self) -> usize {
            self.packages.iter().filter(|p| p.state == AnnouncementState::Active && p.ruleId.is_some()).count()
        }
    }

    #[test]
    fn amazonOrderIsSplitShippedAndDelivered() {
        let mut order = Order::new();

        // Order confirmation, Monday 23 Nov: Sa / Fr / Mi.
        let confirmed = localTime(11, 23, 8);
        assert_eq!(
            order.announce(&["Nagellack"], fullDay(11, 28), confirmed),
            vec![RuleAction::Create { packageNo: 1 }]
        );
        // The second package makes the first one "(1)".
        assert_eq!(
            order.announce(
                &["Wandteppich", "Kleinteilboxen", "Etikettendrucker", "Gießkanne"],
                fullDay(11, 27),
                confirmed
            ),
            vec![
                RuleAction::Create { packageNo: 2 },
                RuleAction::Rename { packageNo: 1, ruleId: 100 }
            ]
        );
        assert_eq!(
            order.announce(&["Regenponcho", "Permanentmarker"], fullDay(11, 25), confirmed),
            vec![RuleAction::Create { packageNo: 3 }]
        );
        assert_eq!(packageLabel(ORDER, 2, order.packages.len()), "302-1111111-1111111 (2)");

        // Wednesday's window passes without a delivery report.
        order.expirePassed(localTime(11, 25, 21));

        // "In Zustellung", Thursday 26 Nov: three of the four Friday products come today.
        let inDelivery = localTime(11, 26, 11);
        let actions = order.announce(&["Etikettendrucker", "Kleinteilboxen", "Wandteppich"], fullDay(11, 26), inDelivery);
        assert_eq!(
            actions,
            vec![
                RuleAction::Create { packageNo: 4 },
                RuleAction::Move {
                    packageNo: 2,
                    ruleId: 101,
                    previousWindow: fullDay(11, 27),
                    revive: false
                },
            ]
        );
        assert_eq!(order.titles(2), vec!["Etikettendrucker", "Kleinteilboxen", "Wandteppich"]);
        // Gießkanne is on its way separately and keeps Friday.
        assert_eq!(order.titles(4), vec!["Gießkanne"]);
        assert_eq!(order.package(4).window, fullDay(11, 27));

        // "Zugestellt", Thursday afternoon: package 2 is complete, its rule goes.
        let actions = order.deliver(&["Etikettendrucker", "Kleinteilboxen", "Wandteppich"], localTime(11, 26, 17));
        assert_eq!(
            actions,
            vec![RuleAction::Delete {
                packageNo: 2,
                ruleId: 101,
                delivered: true
            }]
        );
        assert_eq!(order.package(2).state, AnnouncementState::Delivered);
        // Still waiting: Saturday (1) and Gießkanne (4); Wednesday (3) has expired.
        assert_eq!(order.activeRules(), 2);
    }

    #[test]
    fn partialDeliveryKeepsTheRule() {
        let mut order = Order::new();
        order.announce(
            &["Etikettendrucker", "Kleinteilboxen", "Wandteppich"],
            fullDay(11, 26),
            localTime(11, 26, 11),
        );
        assert!(order.deliver(&["Etikettendrucker", "Kleinteilboxen"], localTime(11, 26, 15)).is_empty());
        assert_eq!(order.package(1).state, AnnouncementState::Active);
        assert_eq!(order.deliver(&["Wandteppich"], localTime(11, 26, 17)).len(), 1);
        assert_eq!(order.package(1).state, AnnouncementState::Delivered);
    }

    #[test]
    fn productsMovingAwayCloseTheirPackage() {
        let mut order = Order::new();
        let confirmed = localTime(11, 23, 8);
        order.announce(&["Nagellack"], fullDay(11, 28), confirmed);
        order.announce(&["Regenponcho"], fullDay(11, 27), confirmed);
        // Both come together after all.
        let actions = order.announce(&["Nagellack", "Regenponcho"], fullDay(11, 26), localTime(11, 26, 9));
        assert!(actions.contains(&RuleAction::Delete {
            packageNo: 2,
            ruleId: 101,
            delivered: false
        }));
        assert_eq!(order.package(2).state, AnnouncementState::Done);
        assert_eq!(order.titles(1), vec!["Nagellack", "Regenponcho"]);
    }

    #[test]
    fn latePackageIsRevivedByANewWindow() {
        let mut order = Order::new();
        order.announce(&["Regenponcho"], fullDay(11, 25), localTime(11, 23, 8));
        order.expirePassed(localTime(11, 25, 21));
        let actions = order.announce(&["Regenponcho"], fullDay(11, 27), localTime(11, 26, 18));
        assert_eq!(
            actions,
            vec![RuleAction::Move {
                packageNo: 1,
                ruleId: 100,
                previousWindow: fullDay(11, 25),
                revive: true
            }]
        );
        assert_eq!(order.package(1).state, AnnouncementState::Active);
    }

    #[test]
    fn olderMailReadAgainChangesNothing() {
        let mut order = Order::new();
        let confirmed = localTime(11, 23, 8);
        order.announce(
            &["Wandteppich", "Kleinteilboxen", "Etikettendrucker", "Gießkanne"],
            fullDay(11, 27),
            confirmed,
        );
        order.announce(
            &["Etikettendrucker", "Kleinteilboxen", "Wandteppich"],
            fullDay(11, 26),
            localTime(11, 26, 11),
        );
        // The order confirmation is read again, e.g. after a re-scan: the newer split stands.
        assert!(
            order
                .announce(
                    &["Wandteppich", "Kleinteilboxen", "Etikettendrucker", "Gießkanne"],
                    fullDay(11, 27),
                    confirmed
                )
                .is_empty()
        );
        assert_eq!(order.titles(1), vec!["Etikettendrucker", "Kleinteilboxen", "Wandteppich"]);
        assert_eq!(order.package(1).window, fullDay(11, 26));
    }

    #[test]
    fn deliveredProductsAreNeverAnnouncedAgain() {
        let mut order = Order::new();
        order.announce(&["Etikettendrucker"], fullDay(11, 26), localTime(11, 26, 11));
        order.deliver(&["Etikettendrucker"], localTime(11, 26, 17));
        // The "In Zustellung" mail of the same day read again.
        assert!(order.announce(&["Etikettendrucker"], fullDay(11, 26), localTime(11, 26, 11)).is_empty());
        assert_eq!(order.packages.len(), 1);
    }

    #[test]
    fn deliveryBeforeAnnouncementIsRemembered() {
        let mut order = Order::new();
        assert!(order.deliver(&["Etikettendrucker"], localTime(11, 26, 17)).is_empty());
        assert_eq!(order.package(1).state, AnnouncementState::Delivered);
        // The announcement comes later (an older mail read after it): no rule.
        assert!(order.announce(&["Etikettendrucker"], fullDay(11, 27), localTime(11, 23, 8)).is_empty());
    }

    #[test]
    fn unreachableDoorbellIsRetriedByTheNextMail() {
        let mut order = Order::new();
        let plan = planAnnouncement(
            &[],
            ORDER,
            &products(&["Nagellack"]),
            &fullDay(11, 28),
            &origin(),
            localTime(11, 23, 8),
            localTime(11, 23, 8),
        );
        // The reconciler could not create the rule: the package is stored without one.
        order.packages = plan.packages;
        assert_eq!(
            order.announce(&["Nagellack"], fullDay(11, 28), localTime(11, 24, 8)),
            vec![RuleAction::Create { packageNo: 1 }]
        );
    }

    #[test]
    fn singlePackageHasNoNumber() {
        assert_eq!(packageLabel(ORDER, 1, 1), ORDER);
        assert_eq!(packageLabel(ORDER, 1, 3), "302-1111111-1111111 (1)");
    }
}
