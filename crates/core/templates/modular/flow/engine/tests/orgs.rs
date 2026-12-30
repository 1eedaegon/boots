//! Organizations: how they are made, joined and left, and that nothing of one
//! is seen in another. `src/server/access_tests.rs` goes through every route.

#[path = "common/desk.rs"]
mod desk;

use desk::{YAML, desk, project, tester};
use flow::{App, Client, WebhookEvent, json};

/// The code of a new invitation to the organization of `who`.
async fn invited(who: &Client, grade: &str) -> String {
    let made = who.post(&format!("/orgs/{}/invites", who.org()), json!({"grade": grade})).await;
    assert_eq!(made.status, 201, "{made:?}");
    made.body["code"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn whoever_makes_an_organization_has_the_first_grade() {
    let tester = tester().await;
    let ann = tester.customer().await;
    let made = ann.post("/orgs", json!({"name": " Acme "})).await;
    assert_eq!((made.status, &made.body["name"], &made.body["grade"]), (201, &json!("Acme"), &json!("owner")));
    let listed = ann.get("/orgs").await;
    assert_eq!(
        listed.body["items"],
        json!([{"id": made.body["id"], "name": "Acme", "grade": "owner", "provider": null}])
    );
    for name in ["", "  ", &"x".repeat(81)] {
        assert_eq!(ann.post("/orgs", json!({"name": name})).await.status, 400);
    }
    let seen = ann.get(&format!("/orgs/{}", made.body["id"].as_str().unwrap())).await;
    assert_eq!(
        (&seen.body["members"], &seen.body["grades"]),
        (&json!({"owner": 1}), &json!(["owner", "member", "viewer"]))
    );
}

#[tokio::test]
async fn an_invitation_is_for_one_person_and_a_week() {
    let tester = tester().await;
    let ann = tester.org().await;
    let (bob, eve) = (tester.customer().await, tester.customer().await);
    let code = invited(&ann, "member").await;
    let (first, second) =
        tokio::join!(bob.post("/join", json!({"code": code})), eve.post("/join", json!({"code": code})));
    let mut both = [first.status, second.status];
    both.sort_unstable();
    assert_eq!(both, [201, 404], "one of two who are quick at once");

    let late = invited(&ann, "viewer").await;
    tester.later("8d").await;
    assert_eq!(tester.customer().await.post("/join", json!({"code": late})).await.status, 404);
    assert_eq!(tester.customer().await.post("/join", json!({"code": "inv_made-up"})).await.status, 404);

    let taken_back = invited(&ann, "viewer").await;
    let listed = ann.get(&format!("/orgs/{}/invites", ann.org())).await;
    for one in listed.body["items"].as_array().unwrap() {
        assert!(!one.to_string().contains(&taken_back) && one.get("code").is_none(), "the code is told once");
        ann.delete(&format!("/orgs/{}/invites/{}", ann.org(), one["id"].as_str().unwrap())).await;
    }
    assert_eq!(tester.customer().await.post("/join", json!({"code": taken_back})).await.status, 404);
}

#[tokio::test]
async fn who_is_put_out_does_not_come_back_by_an_invitation_of_their_own() {
    let tester = tester().await;
    let ann = tester.org().await;
    let bob = tester.member(&ann, "owner").await;
    let code = invited(&bob, "owner").await;
    assert_eq!(ann.delete(&format!("/orgs/{}/members/{}", ann.org(), bob.id)).await.status, 204);
    assert_eq!(bob.post("/join", json!({"code": code})).await.status, 404);
    assert_eq!(tester.customer().await.post("/join", json!({"code": code})).await.status, 404);
    // Nor does it hold again once they are back, or their account is.
    assert_eq!(bob.post("/join", json!({"code": invited(&ann, "owner").await})).await.status, 201);
    assert_eq!(tester.customer().await.post("/join", json!({"code": code})).await.status, 404);
    // The same if they were blocked meanwhile.
    let code = invited(&bob.within(ann.org()), "owner").await;
    let admin = tester.admin().await;
    for blocked in [true, false] {
        admin.patch(&format!("/accounts/{}", bob.id), json!({"blocked": blocked})).await;
    }
    assert_eq!(tester.customer().await.post("/join", json!({"code": code})).await.status, 404);
}

#[tokio::test]
async fn what_someone_put_out_was_doing_is_not_kept() {
    let tester = tester().await;
    let ann = tester.org().await;
    let bob = tester.member(&ann, "member").await;
    let path = format!("/orgs/{}/members/{}", ann.org(), bob.id);
    let (late, out) = tokio::join!(bob.post("/think", json!({})), async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        ann.delete(&path).await
    });
    assert_eq!((late.status, out.status), (404, 204), "{late:?}");
    assert_eq!(ann.get("/project").await.body["items"], json!([]));
}

#[tokio::test]
async fn joining_twice_keeps_the_grade_and_the_code() {
    let tester = tester().await;
    let ann = tester.org().await;
    let code = invited(&ann, "viewer").await;
    assert_eq!(ann.post("/join", json!({"code": code})).await.status, 409);
    assert_eq!(ann.get(&format!("/orgs/{}", ann.org())).await.body["grade"], "owner");
    assert_eq!(tester.customer().await.post("/join", json!({"code": code})).await.status, 201);
}

#[tokio::test]
async fn an_organization_keeps_an_owner() {
    let tester = tester().await;
    let ann = tester.org().await;
    let path = |id: &str| format!("/orgs/{}/members/{id}", ann.org());
    assert_eq!(ann.delete(&path(&ann.id)).await.status, 409);
    assert_eq!(ann.patch(&path(&ann.id), json!({"grade": "viewer"})).await.status, 409);
    assert_eq!(ann.patch(&path(&ann.id), json!({"grade": "owner"})).await.status, 200, "nothing changes");
    for _ in 0..10 {
        // Each could go alone; both at once cannot.
        let bob = tester.member(&ann, "owner").await;
        let (ann_id, bob_id) = (path(&ann.id), path(&bob.id));
        let down = json!({"grade": "member"});
        let (one, other) = tokio::join!(ann.patch(&ann_id, &down), bob.patch(&bob_id, &down));
        let mut both = [one.status, other.status];
        both.sort_unstable();
        assert_eq!(both, [200, 409]);
        let org = ann.get(&format!("/orgs/{}", ann.org())).await;
        assert_eq!(org.body["members"]["owner"], 1, "{org:?}");
        // Ann again owns it alone.
        let (up, by) = (json!({"grade": "owner"}), if one.status == 200 { &bob } else { &ann });
        by.patch(&ann_id, &up).await;
        assert_eq!(ann.delete(&bob_id).await.status, 204);
    }
}

#[tokio::test]
async fn one_person_sees_each_organization_apart() {
    let tester = tester().await;
    let (here, there) = (tester.org().await, tester.org().await);
    let ann = tester.member(&here, "member").await;
    let joined = ann.post("/join", json!({"code": invited(&there, "viewer").await})).await;
    assert_eq!(joined.status, 201);
    let elsewhere = ann.within(there.org());
    let (own, other) = (project(&ann).await, project(&there).await);

    let ids = |answer: flow::Answer| {
        answer.body["items"].as_array().unwrap().iter().map(|one| one["id"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(ids(ann.get("/project").await), [json!(own)]);
    assert_eq!(ids(elsewhere.get("/project").await), [json!(other)]);
    assert_eq!(ann.get(&format!("/project/{other}")).await.status, 404);
    assert_eq!(elsewhere.get(&format!("/project/{own}")).await.status, 404);
    assert_eq!(elsewhere.post("/project", json!({"name": "x"})).await.status, 403, "only a viewer there");
    // The path says the same as the header, and counts if both are there.
    assert_eq!(ids(ann.get(&format!("/orgs/{}/project", there.org())).await), [json!(other)]);
    let nowhere = ann.within("");
    assert_eq!(nowhere.get("/project").await.status, 400);
    assert_eq!(nowhere.post(&format!("/project/{own}/archive"), json!({})).await.status, 400);
    assert_eq!(ann.within("nothing").get("/project").await.status, 404);

    // A run is not found by the path of another organization, though they are in both.
    let run = ann.post(&format!("/project/{own}/look"), json!({})).await;
    let run = run.body["id"].as_str().unwrap();
    assert_eq!(ann.get(&format!("/orgs/{}/runs/{run}", here.org())).await.status, 200);
    assert_eq!(ann.get(&format!("/orgs/{}/runs/{run}", there.org())).await.status, 404);

    // The same idempotency key is another request in another organization.
    let (one, two) = (
        ann.send("POST", &format!("/project/{own}/look"), json!({}), Some("k")).await,
        elsewhere.send("POST", &format!("/project/{other}/look"), json!({}), Some("k")).await,
    );
    assert_eq!((one.status, two.status), (200, 200));
    assert_ne!(one.body["id"], two.body["id"]);
}

#[tokio::test]
async fn who_was_put_out_is_turned_away_at_once() {
    let tester = tester().await;
    let ann = tester.org().await;
    let bob = tester.member(&ann, "member").await;
    let id = project(&bob).await;
    let run = bob.post("/delete", json!({})).await;
    let run = format!("/runs/{}", run.body["id"].as_str().unwrap());
    assert_eq!(ann.delete(&format!("/orgs/{}/members/{}", ann.org(), bob.id)).await.status, 204);
    for answer in [
        bob.get("/project").await,
        bob.get(&format!("/project/{id}")).await,
        bob.patch(&format!("/project/{id}"), json!({"name": "y"})).await,
        bob.post(&format!("/project/{id}/archive"), json!({})).await,
        bob.get(&run).await,
        bob.get(&format!("{run}/watch")).await,
        bob.get("/tasks").await,
        bob.get(&format!("/orgs/{}", ann.org())).await,
    ] {
        assert_eq!(answer.status, 404, "{answer:?}");
    }
    assert_eq!(bob.get("/note").await.status, 200, "what is their own stays");
    assert_eq!(bob.get("/orgs").await.body["items"], json!([]));
    assert_eq!(ann.get(&format!("/project/{id}")).await.status, 200, "what they made is the organization's");
}

#[tokio::test]
async fn a_step_asks_within_the_organization() {
    let tester = tester().await;
    let (ann, other) = (tester.org().await, tester.org().await);
    let (bob, eve) = (tester.member(&ann, "member").await, tester.member(&ann, "member").await);
    let run = bob.post("/delete", json!({})).await;
    let step = |name: &str| format!("/runs/{}/{name}", run.body["id"].as_str().unwrap());
    assert_eq!(other.get("/tasks").await.body["items"], json!([]));
    assert_eq!(eve.get("/tasks").await.body["items"], json!([]));
    assert_eq!(ann.get("/tasks").await.body["items"][0]["flow"], "delete");
    assert_eq!(ann.within("").get("/tasks").await.body["items"], json!([]), "it is not one of the app's own");
    let yes = json!({"outcome": "yes"});
    assert_eq!(other.post(&step("sure"), &yes).await.status, 404);
    assert_eq!(eve.post(&step("sure"), &yes).await.status, 404);
    assert_eq!(bob.post(&step("sure"), &yes).await.status, 403);
    assert_eq!(ann.post(&step("sure"), &yes).await.status, 202);
    assert_eq!(bob.get("/tasks").await.body["items"][0]["step"], "agree");
    assert_eq!(ann.post(&step("agree"), json!({})).await.status, 403);
    assert_eq!(bob.post(&step("agree"), json!({})).await.state(), "done");
}

#[tokio::test]
async fn tasks_of_the_app_are_listed_along_with_those_of_the_organization() {
    let tester = tester().await;
    let ann = tester.org().await;
    let clerk = tester.someone("clerk").await;
    clerk.post("/join", json!({"code": invited(&ann, "owner").await})).await;
    let clerk = clerk.within(ann.org());
    tester.customer().await.post("/help", json!({})).await;
    ann.post("/delete", json!({})).await;
    let flows = |answer: flow::Answer| {
        let items = answer.body["items"].as_array().unwrap();
        // Those made in the same millisecond are in no order.
        let mut flows: Vec<_> = items.iter().map(|task| task["flow"].as_str().unwrap().to_owned()).collect();
        flows.sort();
        flows
    };
    assert_eq!(flows(clerk.get("/tasks").await), ["delete", "help"]);
    assert_eq!(flows(clerk.within("").get("/tasks").await), ["help"]);
    assert_eq!(flows(clerk.get(&format!("/orgs/{}/tasks", ann.org())).await), ["delete"]);
    assert!(flows(ann.get("/tasks").await).is_empty(), "another owner has to approve it");
}

#[tokio::test]
async fn a_handler_reaches_only_its_organization() {
    let tester = tester().await;
    let (ann, other) = (tester.org().await, tester.org().await);
    let (own, theirs) = (project(&ann).await, project(&other).await);
    for how in ["get", "mine", "tell", "find", "list", "put", "delete"] {
        for (id, found) in [(&theirs, false), (&own, true)] {
            let run = ann.post("/reach", json!({"project": id, "how": how})).await;
            let seen = &run.body["steps"]["try"]["out"]["found"];
            assert_eq!((run.status, seen), (200, &json!(found)), "{how}: {run:?}");
        }
    }
    // Events start flows where they are of, and are in the history of what they are about.
    for (id, how, found) in [(other.org(), "org", false), (ann.org(), "org", true), ("not-yet", "tell", false)] {
        let run = ann.post("/reach", json!({"project": id, "how": how})).await;
        assert_eq!(run.body["steps"]["try"]["out"]["found"], json!(found), "{how} {id}");
    }
    assert!(other.get("/log").await.body["items"].as_array().unwrap().iter().all(|log| log["note"] != "hello"));
    let owned = ann.post("/reach", json!({"project": own, "how": "owned"})).await;
    assert_eq!(owned.body["steps"]["try"]["out"]["found"], false, "it is not found by an account");
    assert_eq!(other.get(&format!("/project/{theirs}")).await.body["name"], "x", "nothing was written");
    assert_eq!(ann.post("/stray", json!({})).await.status, 422, "it would be of no organization");
}

#[tokio::test]
async fn an_id_another_organization_had_is_not_taken_over() {
    let tester = tester().await;
    let (ann, other) = (tester.org().await, tester.org().await);
    let theirs = project(&other).await;
    assert_eq!(other.delete(&format!("/project/{theirs}")).await.status, 204);
    let run = ann.post("/reach", json!({"project": theirs, "how": "put"})).await;
    assert_eq!(run.body["steps"]["try"]["out"]["found"], false);
    assert_eq!(ann.get(&format!("/project/{theirs}/history")).await.status, 404);
}

#[tokio::test]
async fn an_event_starts_a_flow_in_the_organization_it_is_of() {
    let tester = tester().await;
    let (ann, other) = (tester.org().await, tester.org().await);
    let id = project(&ann).await;
    let logs = ann.get("/log").await;
    assert_eq!((&logs.body["items"][0]["project"], &logs.body["items"][0]["owner"]), (&json!(id), &json!(ann.org())));
    assert_eq!(other.get("/log").await.body["items"], json!([]));
    tester.member(&other, "viewer").await;
    assert_eq!(other.get("/log").await.body["items"][0]["note"], "hello");
}

#[tokio::test]
async fn an_event_from_outside_is_of_the_organization_of_its_record() {
    let tester = tester().await;
    let (ann, other) = (tester.org().await, tester.org().await);
    let id = project(&ann).await;
    // The hook knows of no organization.
    for about in [id.as_str(), "unknown"] {
        tester.webhook("calendar", WebhookEvent::new("project.due", about)).await;
    }
    let due = ann.get("/log?note=due").await;
    assert_eq!((due.body["items"].as_array().unwrap().len(), &due.body["items"][0]["project"]), (1, &json!(id)));
    assert_eq!(other.get("/log").await.body["items"], json!([]));
    let all = tester.admin().await.get("/log?note=due").await;
    assert_eq!(all.body["items"].as_array().unwrap().len(), 1, "nothing starts for one there is not");
}

#[tokio::test]
async fn a_flow_counts_only_what_is_of_its_organization() {
    let tester = tester().await;
    let (ann, other) = (tester.org().await, tester.org().await);
    let (id, _) = (project(&ann).await, project(&other).await);
    let run = ann.post(&format!("/project/{id}/archive"), json!({})).await;
    assert_eq!(run.body["steps"]["mark"]["out"], json!({"org": ann.org(), "grade": "owner", "seen": 1}));
}

#[test]
fn what_does_not_fit_together_is_told() {
    let told = |yaml: &str| App::new(yaml).check().map(|_| ()).unwrap_err().join("\n");
    let of = |more: &str| format!("name: a\norgs: [owner, member]\n{more}");
    let cases = [
        ("name: a\nrecords: { p: { of: org } }".to_owned(), "needs the grades"),
        ("name: a\norgs: [all, admin, x, x]".to_owned(), "`admin` has a meaning"),
        ("name: a\norgs: [x, x]".to_owned(), "there twice"),
        (of("records: { p: { of: team } }"), "`team` is not `org`"),
        (of("records: { p: { of: org, crud: customer } }"), "no grade `customer`"),
        (of("records: { p: { crud: member } }"), "no role `member`"),
        (of("records: { members: {} }"), "uses this name itself"),
        (of("flows: { f: { on: POST /invites, as: customer, steps: { s: } } }"), "uses `/invites` itself"),
        (of("flows: { f: { on: every 1h, of: org, steps: { s: } } }"), "one run for the whole app"),
        (of("records: { p: { of: org } }\nflows: { f: { on: p.created, steps: { s: } } }"), "has to be `of: org` too"),
        (of("records: { p: {} }\nflows: { f: { on: p.created, of: org, steps: { s: } } }"), "cannot be `of: org`"),
        (of("flows: { f: { on: org.joined, steps: { s: } } }"), "has to be `of: org` too"),
        (
            of(
                "records: { p: { of: org } }\nflows: { f: { on: 'POST /p/{id}/x', as: customer, about: p, steps: { s: } } }",
            ),
            "has to be `of: org` too",
        ),
        (of("flows: { f: { on: POST /x, of: org, as: member, steps: { s: { ask: clerk } } } }"), "no grade `clerk`"),
    ];
    for (yaml, why) in cases {
        let problems = told(&yaml);
        assert!(problems.contains(why), "{yaml}\n{problems}");
    }
    // Without organizations their names are free.
    let app = App::new("name: a\nrecords: { members: {}, orgs: {}, org: {}, invites: {} }");
    assert!(app.check().is_ok());
    assert!(desk().check().is_ok(), "{YAML}");
}
