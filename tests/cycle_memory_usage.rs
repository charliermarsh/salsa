#![cfg(all(feature = "inventory", feature = "salsa_unstable"))]

use salsa::{Database, Setter};

#[salsa::input]
struct Member {
    #[returns(copy)]
    value: u32,
}

#[salsa::input(singleton)]
struct Group {
    #[returns(ref)]
    members: Vec<Member>,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn group_max(db: &dyn Database) -> u32 {
    // Grow both the inherited list and the number of participants. Only
    // every 32nd member needs to close the cycle to distinguish linear from
    // quadratic storage. This keeps the test affordable under Miri.
    Group::get(db)
        .members(db)
        .iter()
        .enumerate()
        .map(|(i, &member)| {
            if i % 32 == 0 {
                member_max(db, member)
            } else {
                member.value(db)
            }
        })
        .max()
        .unwrap()
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn member_max(db: &dyn Database, member: Member) -> u32 {
    member.value(db).max(group_max(db))
}

fn metadata(db: &mut salsa::DatabaseImpl) -> usize {
    <dyn Database>::memory_usage(db)
        .queries
        .values()
        .map(|q| q.size_of_metadata())
        .sum()
}

#[test]
fn participants_share_inputs_even_after_growing_a_cycle() {
    let mut db = salsa::DatabaseImpl::new();
    let members = (0..256).map(|_| Member::new(&db, 1)).collect();
    let group = Group::new(&db, members);
    assert_eq!(group_max(&db), 1);

    // Releasing displaced iterations doesn't change the live allocations.
    let before = metadata(&mut db);
    db.trigger_lru_eviction();
    assert_eq!(before, metadata(&mut db));

    let mut members = group.members(&db).clone();
    members.extend((0..256).map(|_| Member::new(&db, 2)));
    group.set_members(&mut db).to(members);
    assert_eq!(group_max(&db), 2);

    // Each participant adds one input. Doubling the group should roughly
    // double the live metadata. Copying the whole list would quadruple it.
    let after = metadata(&mut db);
    assert!(after < 3 * before, "grew from {before} to {after} bytes");
    db.trigger_lru_eviction();
    assert_eq!(after, metadata(&mut db));
}
