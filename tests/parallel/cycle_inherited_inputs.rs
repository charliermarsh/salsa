use salsa::Setter;

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::input]
struct Member {
    #[returns(copy)]
    value: u32,
    #[returns(copy)]
    bonus: u32,
}

#[salsa::input(singleton)]
struct Group {
    #[returns(ref)]
    members: Vec<Member>,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn group_max(db: &dyn KnobsDatabase) -> u32 {
    let members = Group::get(db).members(db);
    let first = member_max(db, members[0]);
    let last = member_max(db, *members.last().unwrap());
    members
        .iter()
        .map(|member| member.value(db))
        .fold(first.max(last), u32::max)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn member_max(db: &dyn KnobsDatabase, member: Member) -> u32 {
    db.signal(1);
    db.wait_for(2);

    // Move this member's value ahead of the inherited inputs. Starting in
    // the second iteration, each participant also reads a distinct new input.
    let value = member.value(db);
    let group = group_max(db);
    if group == 0 {
        value
    } else {
        value.max(group).max(member.bonus(db))
    }
}

#[test]
fn inherited_inputs_survive_claim_transfer() {
    let check = || {
        let mut db = Knobs::default();
        let members: Vec<_> = (0..256).map(|_| Member::new(&db, 1, 0)).collect();
        let first = members[0];
        let middle = members[128];
        let last = members[255];
        Group::new(&db, members);

        // Have the worker claim the first member. Once the group blocks on
        // it, let the worker close the cycle and transfer its claim.
        let worker = db.clone();
        db.signal_on_will_block(2);
        let result = thread::spawn(move || member_max(&worker, first));
        db.wait_for(1);
        assert_eq!(group_max(&db), 1);
        assert_eq!(result.join().unwrap(), 1);

        // Both participants inherit the same group inputs. Merging them
        // must still pick up the last member's newly read bonus.
        last.set_bonus(&mut db).to(5);
        assert_eq!(group_max(&db), 5);

        // Enter through a participant that only reads the middle value
        // indirectly, even after the worker that started the cycle exited.
        middle.set_value(&mut db).to(7);
        assert_eq!(member_max(&db, first), 7);

        // Undo the edit and enter through the other participant. Its bonus
        // should once again determine the maximum.
        middle.set_value(&mut db).to(1);
        assert_eq!(member_max(&db, last), 5);
    };

    #[cfg(feature = "shuttle")]
    shuttle::check_random(check, 10);
    #[cfg(not(feature = "shuttle"))]
    check();
}
