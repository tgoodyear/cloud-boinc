//! The job pipeline against SQLite, with the scheduler's writes done by hand.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use async_trait::async_trait;
use cb_core::model::{JobResult, Workunit};
use cb_core::pipeline::{due_workunits, transition, Ctx};
use cb_core::purge::{commit_purge, plan_purge, purge_pass};
use cb_core::work::{
    acknowledge_assimilation, acknowledge_assimilation_report, cancel_workunits, create_work,
    ready_to_assimilate, reopen_assimilation, Assign, AssignTarget, AssimilateList, CancelTarget,
    JobSpec, Submission,
};
use cb_core::{Config, CoreError, CoreResult, FileKind, FileStat, Files, Webhook, NEVER};
use cb_crypto::Signer;
use cb_db::{query, query_one, stmt, Db, DbResult, Rows, Stmt};
use cb_proto::consts::*;
use cb_sqlite::SqliteDb;
use futures_lite::future::block_on;

const INPUT_TEMPLATE: &str = "<input_template>\n<workunit>\n<rsc_fpops_est>1e12</rsc_fpops_est>\n<delay_bound>3600</delay_bound>\n</workunit>\n</input_template>\n";
const RESULT_TEMPLATE: &str = "<output_template>\n<file_info>\n    <name><OUTFILE_0/></name>\n    <generated_locally/>\n    <upload_when_present/>\n    <max_nbytes>5000000</max_nbytes>\n    <url><UPLOAD_URL/></url>\n</file_info>\n<result>\n    <file_ref>\n        <file_name><OUTFILE_0/></file_name>\n        <open_name>out</open_name>\n    </file_ref>\n</result>\n</output_template>\n";

#[derive(Default)]
struct MemFiles {
    objects: RefCell<HashMap<(FileKind, String), FileStat>>,
    archive: RefCell<HashMap<String, Vec<u8>>>,
    fail: Cell<bool>,
    /// Names whose `stat` fails, the rest of the bucket being fine.
    fail_stat: RefCell<Vec<String>>,
}

#[async_trait(?Send)]
impl Files for MemFiles {
    async fn stat(&self, kind: FileKind, name: &str) -> CoreResult<Option<FileStat>> {
        if self.fail.get() || self.fail_stat.borrow().iter().any(|n| n == name) {
            return Err(CoreError::Files("down".into()));
        }
        Ok(self
            .objects
            .borrow()
            .get(&(kind, name.to_string()))
            .cloned())
    }
    async fn delete(&self, kind: FileKind, names: &[String]) -> CoreResult<()> {
        for n in names {
            self.objects.borrow_mut().remove(&(kind, n.clone()));
        }
        Ok(())
    }
    async fn put(&self, kind: FileKind, name: &str, bytes: Vec<u8>) -> CoreResult<()> {
        if self.fail.get() {
            return Err(CoreError::Files("down".into()));
        }
        assert_eq!(kind, FileKind::Archive);
        self.archive.borrow_mut().insert(name.to_string(), bytes);
        Ok(())
    }
}

struct NoWebhook;

#[async_trait(?Send)]
impl Webhook for NoWebhook {
    async fn post_json(
        &self,
        _url: &str,
        _body: &serde_json::Value,
    ) -> CoreResult<serde_json::Value> {
        Err(CoreError::Invalid("no webhook".into()))
    }
}

/// A validator endpoint that records its calls and answers with `reply`,
/// or fails when there is none.
#[derive(Default)]
struct Hook {
    calls: RefCell<Vec<serde_json::Value>>,
    reply: RefCell<Option<serde_json::Value>>,
}

#[async_trait(?Send)]
impl Webhook for Hook {
    async fn post_json(
        &self,
        _url: &str,
        body: &serde_json::Value,
    ) -> CoreResult<serde_json::Value> {
        self.calls.borrow_mut().push(body.clone());
        self.reply
            .borrow()
            .clone()
            .ok_or_else(|| CoreError::Invalid("no webhook".into()))
    }
}

struct World {
    hook: Hook,
    db: SqliteDb,
    files: MemFiles,
    config: Config,
    signer: Signer,
    seq: Cell<u32>,
}

impl World {
    fn new(validator: &str) -> World {
        let db = SqliteDb::with_schema().unwrap();
        let (private, _public) = cb_crypto::generate_key_pair().unwrap();
        let mut config = Config::parse("<config><master_url>https://p.example/</master_url><delete_delay_hours>1</delete_delay_hours></config>").unwrap();
        config.daily_result_quota = 100;
        block_on(db.batch(vec![
            stmt!("INSERT INTO app (id, create_time, name, user_friendly_name, validator, target_nresults) VALUES (1, 0, 'a', 'A', ?, 2)", validator),
            stmt!("INSERT INTO user (id, create_time, email_addr, name, authenticator) VALUES (1, 0, 'u@example.com', 'u', 'auth1')"),
            stmt!("INSERT INTO host (id, create_time, userid) VALUES (1, 0, 1), (2, 0, 1), (3, 0, 1)"),
            stmt!("INSERT INTO host_app_version (host_id, app_version_id, max_jobs_per_day) VALUES (1, 7, 10), (2, 7, 10), (3, 7, 10)"),
        ]))
        .unwrap();
        World {
            hook: Hook::default(),
            db,
            files: MemFiles::default(),
            config,
            signer: Signer::new(&private).unwrap(),
            seq: Cell::new(0),
        }
    }

    fn rand(&self) -> u32 {
        self.seq.set(self.seq.get() + 1);
        self.seq.get()
    }

    fn submit(&self, name: &str, now: i64, quorum: i32, target: i32) -> i64 {
        self.submit_job(
            JobSpec {
                name: name.into(),
                min_quorum: Some(quorum),
                target_nresults: Some(target),
                ..Default::default()
            },
            now,
        )
    }

    /// A job for user 1's hosts; the config must enable assignment.
    fn submit_assigned(&self, name: &str, now: i64, quorum: i32, target: i32) -> i64 {
        self.submit_job(
            JobSpec {
                name: name.into(),
                min_quorum: Some(quorum),
                target_nresults: Some(target),
                assign: Some(Assign {
                    target: AssignTarget::User,
                    id: 1,
                }),
                ..Default::default()
            },
            now,
        )
    }

    fn submit_job(&self, job: JobSpec, now: i64) -> i64 {
        self.submit_job_with(job, RESULT_TEMPLATE, now)
    }

    fn submit_job_with(&self, job: JobSpec, result_template: &str, now: i64) -> i64 {
        let sub = Submission {
            app: "a".into(),
            input_template: INPUT_TEMPLATE.into(),
            result_template: result_template.into(),
            jobs: vec![job],
        };
        let random = || self.rand();
        let out = block_on(create_work(
            &self.db,
            &self.config,
            Some(&self.signer),
            now,
            &random,
            &sub,
        ))
        .unwrap();
        assert_eq!(out[0].error, None);
        out[0].workunit_id
    }

    fn transition(&self, wu: i64, now: i64) -> cb_core::pipeline::TransitionReport {
        self.transition_on(&self.db, wu, now)
    }

    fn transition_on(&self, db: &dyn Db, wu: i64, now: i64) -> cb_core::pipeline::TransitionReport {
        let random = || self.rand();
        let ctx = Ctx {
            db,
            files: &self.files,
            webhook: &self.hook,
            config: &self.config,
            signer: Some(&self.signer),
            now,
            random: &random,
        };
        block_on(transition(&ctx, wu)).unwrap()
    }

    fn wu(&self, id: i64) -> Workunit {
        block_on(query_one(
            &self.db,
            stmt!("SELECT * FROM workunit WHERE id = ?", id),
        ))
        .unwrap()
        .unwrap()
    }

    fn results(&self, wu: i64) -> Vec<JobResult> {
        block_on(query(
            &self.db,
            stmt!("SELECT * FROM result WHERE workunitid = ? ORDER BY id", wu),
        ))
        .unwrap()
    }

    /// What the scheduler does when it sends a result, unsent or reserved.
    fn dispatch(&self, r: &JobResult, host: i64, now: i64) {
        block_on(self.db.batch(vec![
            stmt!(
                "UPDATE result SET server_state = 4, hostid = ?, userid = 1, sent_time = ?, report_deadline = ?, app_version_id = 7, flops_estimate = 2e9 WHERE id = ? AND server_state IN (1, 2)",
                host,
                now,
                now + 3600,
                r.id
            ),
            stmt!("UPDATE workunit SET transition_time = min(transition_time, ?), rev = rev + 1 WHERE id = ?", now + 3600, r.workunitid),
        ]))
        .unwrap();
    }

    /// What the scheduler does when a host reports a result; `content`
    /// stands for the uploaded output.
    fn report(&self, r: &JobResult, now: i64, content: Option<&str>, exit_status: i32) {
        let outcome = if content.is_some() {
            RESULT_OUTCOME_SUCCESS
        } else {
            RESULT_OUTCOME_CLIENT_ERROR
        };
        if let Some(c) = content {
            let name = cb_core::template::output_files(&r.xml_doc_in)[0]
                .name
                .clone();
            self.files.objects.borrow_mut().insert(
                (FileKind::Upload, name),
                FileStat {
                    nbytes: c.len() as u64,
                    md5: cb_crypto::md5_hex(c.as_bytes()),
                },
            );
        }
        block_on(self.db.batch(vec![
            stmt!(
                "UPDATE result SET server_state = 5, outcome = ?, received_time = ?, elapsed_time = 100, exit_status = ? WHERE id = ?",
                outcome,
                now,
                exit_status,
                r.id
            ),
            stmt!("UPDATE workunit SET transition_time = ?, rev = rev + 1 WHERE id = ?", now, r.workunitid),
        ]))
        .unwrap();
    }

    fn scalar(&self, sql: &str) -> f64 {
        let rows = block_on(self.db.run(cb_db::Stmt::new(sql))).unwrap();
        rows.rows[0]
            .values()
            .next()
            .and_then(|v| v.as_f64())
            .unwrap()
    }
}

#[test]
fn quorum_one_job_runs_to_deletion() {
    let w = World::new("trivial");
    let before = w.db.rows_written();
    let wu = w.submit("j1", 1000, 1, 1);
    let rs = w.results(wu);
    assert_eq!(rs.len(), 1);
    assert_eq!(rs[0].name, "j1_0");
    assert_eq!(rs[0].server_state, RESULT_SERVER_STATE_UNSENT);
    assert!(rs[0].xml_doc_in.contains("<xml_signature>"));
    assert!(rs[0]
        .xml_doc_in
        .contains("<url>https://p.example/upload/file_upload_handler</url>"));
    assert!(block_on(due_workunits(&w.db, 1000, 10)).unwrap().is_empty());

    w.dispatch(&rs[0], 1, 1100);
    assert_eq!(w.wu(wu).transition_time, 4700);
    w.report(&rs[0], 1200, Some("out"), 0);
    assert_eq!(block_on(due_workunits(&w.db, 1200, 10)).unwrap(), vec![wu]);

    let rep = w.transition(wu, 1200);
    assert_eq!(rep.attempts, 1);
    assert_eq!(rep.results_valid, 1);
    assert!(rep.assimilate_ready);
    let wurow = w.wu(wu);
    assert_eq!(wurow.canonical_resultid, rs[0].id);
    assert_eq!(wurow.assimilate_state, ASSIMILATE_READY);
    assert_eq!(wurow.transition_time, NEVER);
    assert_eq!(wurow.need_validate, 0);
    let r = &w.results(wu)[0];
    assert_eq!(r.validate_state, VALIDATE_STATE_VALID);
    // 2e9 FLOPS for 100 s, in cobblestones
    let credit = 2e9 * 100.0 * 200.0 / 86400e9;
    assert!((r.granted_credit - credit).abs() < 1e-9);
    assert!((w.scalar("SELECT total_credit FROM host WHERE id = 1") - credit).abs() < 1e-9);
    assert!((w.scalar("SELECT total_credit FROM user WHERE id = 1") - credit).abs() < 1e-9);
    // The leaderboards' "jobs completed".
    assert_eq!(w.scalar("SELECT valid_results FROM host WHERE id = 1"), 1.0);
    assert_eq!(w.scalar("SELECT valid_results FROM user WHERE id = 1"), 1.0);
    assert_eq!(w.scalar("SELECT valid_results FROM host WHERE id = 2"), 0.0);
    assert_eq!(
        w.scalar("SELECT avg_turnaround FROM host WHERE id = 1"),
        100.0
    );
    assert_eq!(
        w.scalar("SELECT max_jobs_per_day FROM host_app_version WHERE host_id = 1"),
        11.0
    );
    // The app is replicated (target 2) and this job is not: no streak credit.
    assert_eq!(
        w.scalar("SELECT consecutive_valid FROM host_app_version WHERE host_id = 1"),
        0.0
    );

    let ready = ready(&w, AssimilateList::Ready, 0, 0, 10).workunits;
    assert_eq!(ready.len(), 1);
    let canonical = ready[0].canonical_result.as_ref().unwrap();
    assert_eq!(canonical.files.len(), 1);
    assert_eq!(canonical.files[0].nbytes, 3);
    assert_eq!(canonical.files[0].open_name.as_deref(), Some("out"));
    assert_eq!(canonical.files[0].index, 0);
    assert_eq!(
        block_on(acknowledge_assimilation(&w.db, &[wu], 1300)).unwrap(),
        vec![wu]
    );
    assert!(block_on(acknowledge_assimilation(&w.db, &[wu], 1300))
        .unwrap()
        .is_empty());

    // Too early to delete: comes back when the delay has passed.
    let rep = w.transition(wu, 1300);
    assert_eq!(rep.files_deleted, 0);
    assert_eq!(rep.transition_time, 1200 + 3600);
    assert_eq!(w.files.objects.borrow().len(), 1);
    // The first transition after the delay only marks the files.
    let rep = w.transition(wu, 4800);
    assert_eq!(rep.files_deleted, 0);
    assert_eq!(rep.transition_time, 4800);
    assert_eq!(w.files.objects.borrow().len(), 1);
    assert_eq!(w.wu(wu).file_delete_state, FILE_DELETE_READY);
    assert_eq!(w.results(wu)[0].file_delete_state, FILE_DELETE_READY);
    let rep = w.transition(wu, 4800);
    assert_eq!(rep.files_deleted, 1);
    assert!(w.files.objects.borrow().is_empty());
    assert_eq!(w.wu(wu).file_delete_state, FILE_DELETE_DONE);
    assert_eq!(w.results(wu)[0].file_delete_state, FILE_DELETE_DONE);
    assert_eq!(w.wu(wu).transition_time, NEVER);

    // The design's write budget for a quorum-1 job, as SQLite counts changes
    // (index writes come on top on D1 and are measured there).
    let written = w.db.rows_written() - before;
    assert!(written <= 18, "{written} rows written");
}

/// Work imported from a stock server carries the stock download URL in its
/// workunit XML. Its files go with the workunit; a file with `<no_delete/>`
/// or on another host stays, as before.
#[test]
fn files_named_by_stock_urls_are_deleted_with_their_workunit() {
    use cb_core::stock::filename_dir;
    let mut w = World::new("trivial");
    w.config = Config::parse(
        "<config><master_url>https://p.example/</master_url>\
         <delete_delay_hours>1</delete_delay_hours>\
         <stock_short_name>testproj</stock_short_name>\
         <uldl_dir_fanout>1024</uldl_dir_fanout></config>",
    )
    .unwrap();
    let wu = w.submit("j1", 1000, 1, 1);
    let stock_url = |host: &str, name: &str| {
        format!(
            "{host}/testproj/download/{}/{name}",
            filename_dir(name, 1024).unwrap()
        )
    };
    let info = |name: &str, url: &str, extra: &str| {
        format!("<file_info>\n    <name>{name}</name>\n    <url>{url}</url>\n{extra}    <md5_cksum>0cc175b9c0f1b6a831c399e269772661</md5_cksum>\n    <nbytes>1</nbytes>\n</file_info>\n")
    };
    let doc = [
        info("in_a", &stock_url("https://p.example", "in_a"), ""),
        // Scheme and host case differ from the master URL's.
        info("in_b", &stock_url("http://P.Example", "in_b"), ""),
        info(
            "in_keep",
            &stock_url("https://p.example", "in_keep"),
            "    <no_delete/>\n",
        ),
        info("in_far", &stock_url("https://mirror.example", "in_far"), ""),
        info("in_native", "https://p.example/download/in_native", ""),
        "<workunit>\n</workunit>\n".to_string(),
    ]
    .concat();
    block_on(w.db.run(stmt!(
        "UPDATE workunit SET xml_doc = ? WHERE id = ?",
        doc.as_str(),
        wu
    )))
    .unwrap();
    for name in ["in_a", "in_b", "in_keep", "in_far", "in_native"] {
        w.files.objects.borrow_mut().insert(
            (FileKind::Download, name.to_string()),
            FileStat {
                nbytes: 1,
                md5: "0cc175b9c0f1b6a831c399e269772661".into(),
            },
        );
    }

    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("out"), 0);
    w.transition(wu, 1200);
    block_on(acknowledge_assimilation(&w.db, &[wu], 1300)).unwrap();
    w.transition(wu, 4800);
    w.transition(wu, 4800);

    let mut left: Vec<String> = w
        .files
        .objects
        .borrow()
        .keys()
        .filter(|(kind, _)| *kind == FileKind::Download)
        .map(|(_, name)| name.clone())
        .collect();
    left.sort();
    assert_eq!(left, ["in_far", "in_keep"]);
    assert_eq!(w.wu(wu).file_delete_state, FILE_DELETE_DONE);
}

#[test]
fn quorum_two_disagreement_gets_a_third_result() {
    let w = World::new("bitwise");
    let wu = w.submit("j2", 1000, 2, 2);
    let rs = w.results(wu);
    assert_eq!(rs.len(), 2);
    w.dispatch(&rs[0], 1, 1100);
    w.dispatch(&rs[1], 2, 1100);
    w.report(&rs[0], 1200, Some("right"), 0);
    let rep = w.transition(wu, 1200);
    assert_eq!(rep.results_valid, 0);
    assert_eq!(w.wu(wu).need_validate, 0);

    w.report(&rs[1], 1300, Some("wrong"), 0);
    let rep = w.transition(wu, 1300);
    assert_eq!(rep.canonical_resultid, 0);
    assert_eq!(rep.results_created, 1);
    let rs = w.results(wu);
    assert_eq!(rs.len(), 3);
    assert_eq!(rs[2].name, "j2_2");
    assert_eq!(rs[0].validate_state, VALIDATE_STATE_INCONCLUSIVE);
    assert_eq!(rs[1].validate_state, VALIDATE_STATE_INCONCLUSIVE);
    assert_eq!(w.wu(wu).target_nresults, 3);

    w.dispatch(&rs[2], 3, 1400);
    w.report(&rs[2], 1500, Some("right"), 0);
    let rep = w.transition(wu, 1500);
    assert_eq!(rep.canonical_resultid, rs[0].id);
    assert_eq!((rep.results_valid, rep.results_invalid), (2, 1));
    let rs = w.results(wu);
    assert_eq!(rs[0].validate_state, VALIDATE_STATE_VALID);
    assert_eq!(rs[1].validate_state, VALIDATE_STATE_INVALID);
    assert_eq!(rs[2].validate_state, VALIDATE_STATE_VALID);
    assert_eq!(rs[1].granted_credit, 0.0);
    assert!(rs[0].granted_credit > 0.0);
    assert_eq!(w.scalar("SELECT total_credit FROM host WHERE id = 2"), 0.0);
    assert_eq!(
        w.scalar("SELECT consecutive_valid FROM host_app_version WHERE host_id = 3"),
        1.0
    );
}

#[test]
fn late_result_is_checked_against_the_canonical_one() {
    let w = World::new("bitwise");
    let wu = w.submit("j3", 1000, 1, 2);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.dispatch(&rs[1], 2, 1100);
    w.report(&rs[0], 1200, Some("right"), 0);
    let rep = w.transition(wu, 1200);
    assert_eq!(rep.canonical_resultid, rs[0].id);
    w.report(&rs[1], 1300, Some("right"), 0);
    let rep = w.transition(wu, 1300);
    assert_eq!(rep.results_valid, 1);
    let rs = w.results(wu);
    assert_eq!(rs[1].validate_state, VALIDATE_STATE_VALID);
    assert_eq!(rs[1].granted_credit, rs[0].granted_credit);
    assert_eq!(w.wu(wu).transition_time, NEVER);
}

#[test]
fn timeout_creates_a_replacement_and_penalises_the_host() {
    let w = World::new("trivial");
    let wu = w.submit("j4", 1000, 1, 1);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    // Not due yet: nothing happens.
    let rep = w.transition(wu, 2000);
    assert_eq!((rep.results_timed_out, rep.results_created), (0, 0));
    assert_eq!(rep.transition_time, 4700);
    let rep = w.transition(wu, 4701);
    assert_eq!((rep.results_timed_out, rep.results_created), (1, 1));
    let rs = w.results(wu);
    assert_eq!(rs[0].outcome, RESULT_OUTCOME_NO_REPLY);
    assert_eq!(rs[1].name, "j4_1");
    assert_eq!(rs[1].server_state, RESULT_SERVER_STATE_UNSENT);
    assert_eq!(
        w.scalar("SELECT max_jobs_per_day FROM host_app_version WHERE host_id = 1"),
        9.0
    );
    assert_eq!(
        w.scalar("SELECT turnaround_n FROM host_app_version WHERE host_id = 1"),
        1.0
    );
    // The timeout is counted for the application and for the project, in the
    // period it happened in; a repeated transition does not count it again.
    assert_eq!(
        w.scalar("SELECT timed_out FROM stats_bucket WHERE appid = 1 AND bucket = 0"),
        1.0
    );
    assert_eq!(
        w.scalar("SELECT timed_out FROM stats_bucket WHERE appid = 0 AND bucket = 0"),
        1.0
    );
    w.transition(wu, 4800);
    assert_eq!(
        w.scalar("SELECT sum(timed_out) FROM stats_bucket WHERE appid = 1"),
        1.0
    );
}

#[test]
fn too_many_errors_fail_the_workunit() {
    let w = World::new("trivial");
    let wu = w.submit("j5", 1000, 1, 1);
    let mut now = 1100;
    loop {
        let rs = w.results(wu);
        let Some(r) = rs
            .iter()
            .find(|r| r.server_state == RESULT_SERVER_STATE_UNSENT)
        else {
            break;
        };
        w.dispatch(r, 1, now);
        w.report(r, now + 10, None, 1);
        w.transition(wu, now + 10);
        now += 100;
        assert!(now < 3000);
    }
    let wurow = w.wu(wu);
    assert_eq!(wurow.error_mask, WU_ERROR_TOO_MANY_ERROR_RESULTS);
    assert_eq!(wurow.assimilate_state, ASSIMILATE_READY);
    assert_eq!(w.results(wu).len(), 4);
    let ready = ready(&w, AssimilateList::Ready, 0, 0, 10).workunits;
    assert_eq!(ready[0].error_mask, WU_ERROR_TOO_MANY_ERROR_RESULTS);
    assert!(ready[0].canonical_result.is_none());
}

#[test]
fn storage_failure_delays_validation() {
    let w = World::new("bitwise");
    let wu = w.submit("j6", 1000, 1, 1);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("x"), 0);
    w.files.fail.set(true);
    let rep = w.transition(wu, 1200);
    assert_eq!(rep.canonical_resultid, 0);
    assert_eq!(rep.transition_time, 1800);
    assert_eq!(w.results(wu).len(), 1);
    w.files.fail.set(false);
    // need_validate was cleared; the retry must still validate.
    let rep = w.transition(wu, 1800);
    assert_eq!(rep.canonical_resultid, rs[0].id);
}

#[test]
fn missing_output_is_a_validate_error() {
    let w = World::new("bitwise");
    let wu = w.submit("j7", 1000, 1, 1);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("x"), 0);
    w.files.objects.borrow_mut().clear();
    let rep = w.transition(wu, 1200);
    assert_eq!(rep.results_created, 1);
    let rs = w.results(wu);
    assert_eq!(rs[0].outcome, RESULT_OUTCOME_VALIDATE_ERROR);
    assert_eq!(rs[0].validate_state, VALIDATE_STATE_INVALID);
}

/// What the pipeline must not do: accept a result whose finished output is
/// not stored, whatever the validator. The sequence is the one an
/// interrupted upload and a recomputation make: pieces of a longer earlier
/// attempt are held under the output's name, the recomputed file is
/// shorter, the size query answers at least its size, the client sends no
/// data and reports success (`upload_when_present` outputs are counted
/// done), and no object exists under `upload/` (see the upload tests). A
/// resend of the task now ends the stale pieces' effect on the size query;
/// this stays as the check behind it for a client that recomputes without
/// being sent the task again.
#[test]
fn a_result_without_its_finished_output_is_not_accepted_by_any_validator() {
    for validator in ["trivial", "bitwise"] {
        let w = World::new(validator);
        let wu = w.submit("j8", 1000, 1, 1);
        let rs = w.results(wu);
        w.dispatch(&rs[0], 1, 1100);
        w.report(&rs[0], 1200, Some("x"), 0);
        let name = cb_core::template::output_files(&rs[0].xml_doc_in)[0]
            .name
            .clone();
        // The stale pieces stay; the finished object was never written.
        w.files.objects.borrow_mut().clear();
        w.files.objects.borrow_mut().insert(
            (FileKind::Partial, format!("{name}/{}/0", "0".repeat(32))),
            FileStat {
                nbytes: 8,
                md5: String::new(),
            },
        );
        let rep = w.transition(wu, 1200);
        assert_eq!(rep.canonical_resultid, 0, "{validator}");
        assert_eq!(rep.results_valid, 0, "{validator}");
        assert_eq!(rep.results_invalid, 1, "{validator}");
        assert_eq!(rep.results_created, 1, "{validator}: work is issued again");
        let wurow = w.wu(wu);
        assert_eq!(wurow.canonical_resultid, 0);
        assert_ne!(wurow.assimilate_state, ASSIMILATE_READY);
        let rs = w.results(wu);
        assert_eq!(rs.len(), 2);
        assert_eq!(rs[0].outcome, RESULT_OUTCOME_VALIDATE_ERROR);
        assert_eq!(rs[0].validate_state, VALIDATE_STATE_INVALID);
        assert_eq!(rs[0].granted_credit, 0.0);
        assert_eq!(w.scalar("SELECT total_credit FROM host WHERE id = 1"), 0.0);
        assert_eq!(rs[1].server_state, RESULT_SERVER_STATE_UNSENT);

        // The reissued result, uploaded this time, is accepted.
        w.dispatch(&rs[1], 2, 1300);
        w.report(&rs[1], 1400, Some("x"), 0);
        let rep = w.transition(wu, 1400);
        assert_eq!(rep.canonical_resultid, rs[1].id, "{validator}");
        assert_eq!(rep.results_valid, 1, "{validator}");
    }
}

#[test]
fn trivial_validator_accepts_results_whose_outputs_are_stored() {
    let w = World::new("trivial");
    let wu = w.submit("j9", 1000, 1, 1);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("x"), 0);
    let rep = w.transition(wu, 1200);
    assert_eq!(rep.canonical_resultid, rs[0].id);
    assert_eq!((rep.results_valid, rep.results_invalid), (1, 0));
    assert!(w.results(wu)[0].granted_credit > 0.0);

    // A late result is checked against the canonical one without looking
    // the canonical result's files up again; it is accepted when its own
    // output is stored.
    let w = World::new("trivial");
    let wu = w.submit("j10", 1000, 1, 2);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.dispatch(&rs[1], 2, 1100);
    w.report(&rs[0], 1200, Some("x"), 0);
    w.transition(wu, 1200);
    assert_eq!(w.wu(wu).canonical_resultid, rs[0].id);
    w.report(&rs[1], 1300, Some("y"), 0);
    let rep = w.transition(wu, 1300);
    assert_eq!((rep.results_valid, rep.results_invalid), (1, 0));
    assert_eq!(w.results(wu)[1].validate_state, VALIDATE_STATE_VALID);
}

#[test]
fn only_required_outputs_must_be_stored() {
    // out0 is required, out1 and out2 are optional; out2 is also not
    // validated, out3 is required and not validated.
    const TEMPLATE: &str = "<output_template>\n\
<file_info><name><OUTFILE_0/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<file_info><name><OUTFILE_1/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<file_info><name><OUTFILE_2/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<file_info><name><OUTFILE_3/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<result>\n\
<file_ref><file_name><OUTFILE_0/></file_name><open_name>a</open_name></file_ref>\n\
<file_ref><file_name><OUTFILE_1/></file_name><open_name>b</open_name><optional/></file_ref>\n\
<file_ref><file_name><OUTFILE_2/></file_name><open_name>c</open_name><optional/><no_validate/></file_ref>\n\
<file_ref><file_name><OUTFILE_3/></file_name><open_name>d</open_name><no_validate/></file_ref>\n\
</result>\n</output_template>\n";
    let put = |w: &World, name: &str| {
        w.files.objects.borrow_mut().insert(
            (FileKind::Upload, name.to_string()),
            FileStat {
                nbytes: 1,
                md5: "m".into(),
            },
        );
    };
    for validator in ["trivial", "bitwise"] {
        // (stored outputs, accepted)
        for (stored, accepted) in [
            (vec![0usize, 3], true),
            (vec![0, 1, 2, 3], true),
            (vec![0], false),
            (vec![3], false),
            (vec![1, 2], false),
        ] {
            let w = World::new(validator);
            let wu = w.submit_job_with(
                JobSpec {
                    name: "j11".into(),
                    min_quorum: Some(1),
                    target_nresults: Some(1),
                    ..Default::default()
                },
                TEMPLATE,
                1000,
            );
            let rs = w.results(wu);
            w.dispatch(&rs[0], 1, 1100);
            w.report(&rs[0], 1200, Some("x"), 0);
            w.files.objects.borrow_mut().clear();
            let outs = cb_core::template::output_files(&rs[0].xml_doc_in);
            assert_eq!(outs.len(), 4);
            for i in &stored {
                put(&w, &outs[*i].name);
            }
            let rep = w.transition(wu, 1200);
            assert_eq!(
                rep.canonical_resultid != 0,
                accepted,
                "{validator} with outputs {stored:?}"
            );
        }
    }
}

#[test]
fn local_only_outputs_are_not_required_in_storage() {
    // out0 is uploaded; out1 is required but has no upload URL, so it stays
    // on the client, and so does out2, which is also not validated. out3 is
    // uploaded and not validated: it must still be stored.
    const TEMPLATE: &str = "<output_template>\n\
<file_info><name><OUTFILE_0/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<file_info><name><OUTFILE_1/></name><generated_locally/></file_info>\n\
<file_info><name><OUTFILE_2/></name><generated_locally/></file_info>\n\
<file_info><name><OUTFILE_3/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<result>\n\
<file_ref><file_name><OUTFILE_0/></file_name><open_name>a</open_name></file_ref>\n\
<file_ref><file_name><OUTFILE_1/></file_name><open_name>b</open_name></file_ref>\n\
<file_ref><file_name><OUTFILE_2/></file_name><open_name>c</open_name><no_validate/></file_ref>\n\
<file_ref><file_name><OUTFILE_3/></file_name><open_name>d</open_name><no_validate/></file_ref>\n\
</result>\n</output_template>\n";
    for validator in ["trivial", "bitwise"] {
        // (stored outputs, accepted)
        for (stored, accepted) in [
            (vec![0usize, 3], true),
            (vec![0, 1, 2, 3], true),
            (vec![0], false),
            (vec![3], false),
            (vec![1, 2], false),
        ] {
            let w = World::new(validator);
            let wu = w.submit_job_with(
                JobSpec {
                    name: "j12".into(),
                    min_quorum: Some(1),
                    target_nresults: Some(1),
                    ..Default::default()
                },
                TEMPLATE,
                1000,
            );
            let rs = w.results(wu);
            w.dispatch(&rs[0], 1, 1100);
            w.report(&rs[0], 1200, Some("x"), 0);
            w.files.objects.borrow_mut().clear();
            let outs = cb_core::template::output_files(&rs[0].xml_doc_in);
            let uploadable: Vec<bool> = outs.iter().map(|o| o.uploadable).collect();
            assert_eq!(uploadable, [true, false, false, true]);
            for i in &stored {
                w.files.objects.borrow_mut().insert(
                    (FileKind::Upload, outs[*i].name.clone()),
                    FileStat {
                        nbytes: 1,
                        md5: "m".into(),
                    },
                );
            }
            let rep = w.transition(wu, 1200);
            assert_eq!(
                rep.canonical_resultid != 0,
                accepted,
                "{validator} with outputs {stored:?}"
            );
            if accepted {
                assert_eq!(rep.results_valid, 1, "{validator}");
            }
        }
    }
}

#[test]
fn cancel_withdraws_unsent_results() {
    let w = World::new("trivial");
    let wu = w.submit("j8", 1000, 1, 1);
    assert_eq!(
        block_on(cancel_workunits(&w.db, &CancelTarget::Ids(vec![wu]), 1100)).unwrap(),
        vec![wu]
    );
    w.transition(wu, 1100);
    let wurow = w.wu(wu);
    assert_eq!(wurow.error_mask, WU_ERROR_CANCELLED);
    assert_eq!(wurow.assimilate_state, ASSIMILATE_READY);
    assert_eq!(w.results(wu)[0].outcome, RESULT_OUTCOME_DIDNT_NEED);
}

#[test]
fn duplicate_and_invalid_jobs_are_reported_per_job() {
    let w = World::new("trivial");
    w.submit("j9", 1000, 1, 1);
    let sub = Submission {
        app: "a".into(),
        input_template: INPUT_TEMPLATE.into(),
        result_template: RESULT_TEMPLATE.into(),
        jobs: vec![
            JobSpec {
                name: "j9".into(),
                min_quorum: Some(1),
                target_nresults: Some(1),
                ..Default::default()
            },
            JobSpec {
                name: "bad name".into(),
                ..Default::default()
            },
            JobSpec {
                name: "j10".into(),
                min_quorum: Some(3),
                target_nresults: Some(2),
                ..Default::default()
            },
            JobSpec {
                name: "j11".into(),
                ..Default::default()
            },
        ],
    };
    let random = || w.rand();
    let out = block_on(create_work(
        &w.db,
        &w.config,
        Some(&w.signer),
        1000,
        &random,
        &sub,
    ))
    .unwrap();
    assert!(out[0].error.is_some() && out[1].error.is_some() && out[2].error.is_some());
    assert!(out[3].error.is_none() && out[3].workunit_id > 0);
    assert_eq!(w.results(out[3].workunit_id).len(), 2);
}

fn ready(
    w: &World,
    list: AssimilateList,
    after: i64,
    since: i64,
    limit: i64,
) -> cb_core::work::ReadyPage {
    block_on(ready_to_assimilate(
        &w.db,
        &w.files,
        Some("a"),
        list,
        after,
        since,
        limit,
    ))
    .unwrap()
}

/// Runs a quorum-1 job until it is ready to assimilate.
fn ready_job(w: &World, name: &str) -> i64 {
    let wu = w.submit(name, 1000, 1, 1);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("out"), 0);
    w.transition(wu, 1200);
    assert_eq!(w.wu(wu).assimilate_state, ASSIMILATE_READY);
    wu
}

const FOUR_FILES: &str = "<output_template>\n\
<file_info><name><OUTFILE_0/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<file_info><name><OUTFILE_1/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<file_info><name><OUTFILE_2/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<file_info><name><OUTFILE_3/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<result>\n\
<file_ref><file_name><OUTFILE_0/></file_name><open_name>a</open_name></file_ref>\n\
<file_ref><file_name><OUTFILE_1/></file_name><open_name>b</open_name><optional/></file_ref>\n\
<file_ref><file_name><OUTFILE_2/></file_name><open_name>c</open_name><optional/></file_ref>\n\
<file_ref><file_name><OUTFILE_3/></file_name></file_ref>\n\
</result>\n</output_template>\n";

fn put_output(w: &World, name: &str) {
    w.files.objects.borrow_mut().insert(
        (FileKind::Upload, name.to_string()),
        FileStat {
            nbytes: 1,
            md5: "m".into(),
        },
    );
}

/// Runs a quorum-1 job to `FILE_DELETE_DONE`; its last change is at 4800.
fn finished_job(w: &World, name: &str) -> i64 {
    let wu = w.submit(name, 1000, 1, 1);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("out"), 0);
    w.transition(wu, 1200);
    block_on(acknowledge_assimilation(&w.db, &[wu], 1300)).unwrap();
    w.transition(wu, 4800);
    w.transition(wu, 4800);
    assert_eq!(w.wu(wu).file_delete_state, FILE_DELETE_DONE);
    wu
}

#[test]
fn purge_archives_then_deletes_finished_workunits() {
    let mut w = World::new("trivial");
    let done = finished_job(&w, "p1");
    let kept = finished_job(&w, "p2_nodelete");
    let open = w.submit("p3", 1000, 1, 1);
    let day = 86400;

    // Off by default.
    let rep = block_on(purge_pass(&w.db, &w.files, &w.config, 100 * day, 10)).unwrap();
    assert_eq!(rep.workunits, 0);
    assert!(w.files.archive.borrow().is_empty());

    w.config.purge_days = 2.0;
    // Not old enough yet.
    let rep = block_on(purge_pass(&w.db, &w.files, &w.config, 4800 + 2 * day, 10)).unwrap();
    assert_eq!(rep, Default::default());

    // A failed archive write leaves the rows in place.
    w.files.fail.set(true);
    assert!(block_on(purge_pass(&w.db, &w.files, &w.config, 3 * day, 10)).is_err());
    w.files.fail.set(false);
    let count = |sql: &str| w.scalar(sql) as i64;
    assert_eq!(count("SELECT count(*) FROM workunit"), 3);

    // Rows of resent results, which go with their results.
    block_on(w.db.run(stmt!(
        "INSERT INTO upload_epoch (name, result_id, epoch) \
         SELECT 'file_of_' || name, id, 1 FROM result WHERE workunitid IN (?, ?)",
        done,
        kept
    )))
    .unwrap();
    assert_eq!(count("SELECT count(*) FROM upload_epoch"), 2);

    let rep = block_on(purge_pass(&w.db, &w.files, &w.config, 3 * day, 10)).unwrap();
    assert_eq!((rep.workunits, rep.results), (1, 1));
    assert_eq!(count("SELECT count(*) FROM upload_epoch"), 1);
    assert_eq!(
        count("SELECT count(*) FROM upload_epoch WHERE name = 'file_of_p2_nodelete_0'"),
        1
    );
    let name = rep.archive.unwrap();
    let archive = w.files.archive.borrow();
    assert_eq!(
        name,
        format!(
            "1970-01-04/wu_{done}_{done}_{}_{}.jsonl",
            3 * day,
            cb_crypto::md5::md5_hex(&archive[&name])
        )
    );
    let lines: Vec<serde_json::Value> = String::from_utf8(archive[&name].clone())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["table"], "workunit");
    assert_eq!(lines[0]["name"], "p1");
    assert_eq!(lines[1]["table"], "result");
    assert_eq!(lines[1]["name"], "p1_0");
    assert_eq!(lines[1]["workunitid"], done);

    // The "nodelete" workunit and the unfinished one stay, with their results.
    assert_eq!(
        count(&format!(
            "SELECT count(*) FROM workunit WHERE id IN ({kept}, {open})"
        )),
        2
    );
    assert_eq!(count("SELECT count(*) FROM workunit"), 2);
    assert_eq!(count("SELECT count(*) FROM result"), 2);
    let rep = block_on(purge_pass(&w.db, &w.files, &w.config, 3 * day, 10)).unwrap();
    assert_eq!(rep, Default::default());
}

#[test]
fn purge_leaves_changed_pending_and_highest_workunits() {
    let mut w = World::new("trivial");
    w.config.purge_days = 2.0;
    let day = 86400;
    let only = finished_job(&w, "q1");
    let count = |sql: &str| w.scalar(sql) as i64;

    // The newest workunit keeps its ID in use.
    assert!(block_on(plan_purge(&w.db, &w.config, 3 * day, 10))
        .unwrap()
        .is_none());
    let second = finished_job(&w, "q2");
    let _newest = w.submit("q3", 1000, 1, 1);

    // A change between the archive read and the delete keeps the workunit.
    let plan = block_on(plan_purge(&w.db, &w.config, 3 * day, 10))
        .unwrap()
        .unwrap();
    block_on(w.db.run(stmt!(
        "UPDATE workunit SET rev = rev + 1 WHERE id = ?",
        only
    )))
    .unwrap();
    let rep = block_on(commit_purge(&w.db, &plan)).unwrap();
    assert_eq!((rep.workunits, rep.results), (1, 1));
    assert_eq!(count("SELECT count(*) FROM workunit"), 2);
    assert_eq!(
        count(&format!(
            "SELECT count(*) FROM result WHERE workunitid = {only}"
        )),
        1
    );
    assert_eq!(
        count(&format!(
            "SELECT count(*) FROM workunit WHERE id = {second}"
        )),
        0
    );

    // A workunit with a transition pending waits for the pipeline.
    block_on(w.db.run(stmt!(
        "UPDATE workunit SET transition_time = 5000 WHERE id = ?",
        only
    )))
    .unwrap();
    assert!(block_on(plan_purge(&w.db, &w.config, 3 * day, 10))
        .unwrap()
        .is_none());
    block_on(w.db.run(stmt!(
        "UPDATE workunit SET transition_time = ? WHERE id = ?",
        NEVER,
        only
    )))
    .unwrap();
    let rep = block_on(purge_pass(&w.db, &w.files, &w.config, 3 * day, 10)).unwrap();
    assert_eq!((rep.workunits, rep.results), (1, 1));
}

#[test]
fn an_errored_assigned_result_gets_a_reserved_replacement() {
    let mut w = World::new("trivial");
    w.config.enable_assignment = true;
    let wu = w.submit_assigned("t1", 1000, 1, 1);
    assert_eq!(w.wu(wu).transitioner_flags, TRANSITION_NO_NEW_RESULTS);
    let rs = w.results(wu);
    assert_eq!(rs.len(), 1);
    assert_eq!(rs[0].server_state, RESULT_SERVER_STATE_INACTIVE);

    w.dispatch(&rs[0], 1, 1500);
    w.report(&w.results(wu)[0], 2000, None, 1);
    let rep = w.transition(wu, 2000);
    assert_eq!(rep.results_created, 1);
    assert_eq!(rep.error_mask, 0);
    let rs = w.results(wu);
    assert_eq!(rs.len(), 2);
    assert_eq!(rs[1].name, "t1_1");
    assert_eq!(rs[1].server_state, RESULT_SERVER_STATE_INACTIVE);

    // Nothing changes until the replacement is claimed.
    let rep = w.transition(wu, 2100);
    assert_eq!(rep.results_created, 0);
    assert_eq!(w.results(wu).len(), 2);
}

#[test]
fn a_canonical_result_retires_reserved_results() {
    let mut w = World::new("trivial");
    w.config.enable_assignment = true;
    // Quorum 1, two instances: the first success is enough.
    let wu = w.submit_assigned("t1", 1000, 1, 2);
    let rs = w.results(wu);
    assert_eq!(rs.len(), 2);
    assert!(rs
        .iter()
        .all(|r| r.server_state == RESULT_SERVER_STATE_INACTIVE));
    w.dispatch(&rs[0], 1, 1500);
    w.report(&w.results(wu)[0], 2000, Some("out"), 0);
    let rep = w.transition(wu, 2000);
    assert_eq!(rep.canonical_resultid, rs[0].id);
    let rs = w.results(wu);
    assert_eq!(rs[1].server_state, RESULT_SERVER_STATE_OVER);
    assert_eq!(rs[1].outcome, RESULT_OUTCOME_DIDNT_NEED);
}

#[test]
fn cancel_retires_reserved_results() {
    let mut w = World::new("trivial");
    w.config.enable_assignment = true;
    let wu = w.submit_assigned("t1", 1000, 1, 2);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1500);
    let ids = block_on(cancel_workunits(&w.db, &CancelTarget::Ids(vec![wu]), 2000)).unwrap();
    assert_eq!(ids, vec![wu]);
    let rs = w.results(wu);
    assert_eq!(rs[0].server_state, RESULT_SERVER_STATE_IN_PROGRESS);
    assert_eq!(rs[1].server_state, RESULT_SERVER_STATE_OVER);
    assert_eq!(rs[1].outcome, RESULT_OUTCOME_DIDNT_NEED);
    let rep = w.transition(wu, 2000);
    assert_eq!(rep.error_mask, WU_ERROR_CANCELLED);
    assert!(rep.assimilate_ready);
    assert_eq!(rep.results_created, 0);
}

#[test]
fn reserved_results_time_out_and_fail_as_upstream() {
    let mut w = World::new("trivial");
    w.config.enable_assignment = true;
    let wu = w.submit_job(
        JobSpec {
            name: "t1".into(),
            min_quorum: Some(1),
            target_nresults: Some(1),
            max_total_results: Some(2),
            max_error_results: Some(2),
            max_success_results: Some(1),
            assign: Some(Assign {
                target: AssignTarget::User,
                id: 1,
            }),
            ..Default::default()
        },
        1000,
    );

    // A workunit holding only a reserved result waits, with the safety-net
    // transition time, and is not failed; upstream's would hold no result.
    let rep = w.transition(wu, 1000);
    assert_eq!(rep.error_mask, 0);
    assert_eq!(rep.results_created, 0);
    assert!(rep.transition_time >= 1000 + 10 * 86400);
    assert_eq!(w.results(wu)[0].server_state, RESULT_SERVER_STATE_INACTIVE);

    // Sent and failed: a reserved replacement, the second and last result.
    w.dispatch(&w.results(wu)[0], 1, 1500);
    w.report(&w.results(wu)[0], 2000, None, 1);
    assert_eq!(w.transition(wu, 2000).results_created, 1);

    // The replacement is sent to another host of the user and times out:
    // one more is needed and none is allowed.
    w.dispatch(&w.results(wu)[1], 2, 3000);
    assert_eq!(w.wu(wu).transition_time, 3000 + 3600);
    let due = block_on(due_workunits(&w.db, 3000 + 3600, 10)).unwrap();
    assert_eq!(due, vec![wu]);
    let rep = w.transition(wu, 3000 + 3600 + 1);
    assert_eq!(rep.results_timed_out, 1);
    assert_eq!(rep.error_mask, WU_ERROR_TOO_MANY_TOTAL_RESULTS);
    assert!(rep.assimilate_ready);
    assert!(w
        .results(wu)
        .iter()
        .all(|r| r.server_state == RESULT_SERVER_STATE_OVER));
}

// ---------------------------------------------------------------------------
// A transition that read a workunit's tasks before an account was deleted.

/// A database that, before the first batch that writes a workunit under a
/// revision check (the commit of a transition), runs the deletion steps of the
/// accounts that are queued: the transition read its tasks, the deletion
/// committed, then the transition commits.
struct DeletionInBetween<'a> {
    inner: &'a SqliteDb,
    now: i64,
    fired: Cell<bool>,
}

#[async_trait(?Send)]
impl Db for DeletionInBetween<'_> {
    async fn batch(&self, stmts: Vec<Stmt>) -> DbResult<Vec<Rows>> {
        let commits = stmts
            .iter()
            .any(|s| s.sql.starts_with("UPDATE workunit SET") && s.sql.contains("AND rev = ?"));
        if commits && !self.fired.replace(true) {
            cb_core::site_delete::delete_account_steps(self.inner, self.now, 14)
                .await
                .unwrap();
        }
        self.inner.batch(stmts).await
    }
}

#[test]
fn a_transition_that_read_the_tasks_of_a_deleted_account_does_not_commit_over_the_deletion() {
    let w = World::new("trivial");
    let wu = w.submit("j1", 1000, 1, 1);
    let r = w.results(wu).remove(0);
    w.dispatch(&r, 1, 1100);
    // The deadline has passed: a transition now writes the task off.
    let late = 5000;
    let rev = w.wu(wu).rev;
    // Account 1 is being deleted (wipe): blocked, and in the queue.
    block_on(w.db.batch(vec![
        stmt!("UPDATE user SET blocked = 1, authenticator = 'deleted_1_x', email_addr = 'deleted_1_x' WHERE id = 1"),
        stmt!("INSERT INTO user_deletion (userid, mode, create_time, gen) VALUES (1, 2, 1, 'deleted_1_x')"),
    ]))
    .unwrap();
    let racing = DeletionInBetween {
        inner: &w.db,
        now: late,
        fired: Cell::new(false),
    };
    let random = || w.rand();
    let ctx = Ctx {
        db: &racing,
        files: &w.files,
        webhook: &NoWebhook,
        config: &w.config,
        signer: Some(&w.signer),
        now: late,
        random: &random,
    };
    let rep = block_on(transition(&ctx, wu)).unwrap();
    assert!(racing.fired.get());
    // The first commit found another revision and read again.
    assert_eq!(rep.attempts, 2, "{rep:?}");
    // The deletion's cancellation stands: the stale transition did not turn it
    // into a timeout.
    let r = &w.results(wu)[0];
    assert_eq!(
        (
            r.server_state,
            r.outcome,
            r.validate_state,
            r.userid,
            r.hostid
        ),
        (
            RESULT_SERVER_STATE_OVER,
            RESULT_OUTCOME_CLIENT_DETACHED,
            VALIDATE_STATE_INVALID,
            0,
            0
        )
    );
    assert!(w.wu(wu).rev > rev + 1);
    // And the account is gone.
    assert_eq!(w.scalar("SELECT count(*) FROM user WHERE id = 1"), 0.0);
    assert_eq!(w.scalar("SELECT count(*) FROM user_deletion"), 0.0);
}

/// One quorum-1 job from dispatch to validation on host 1 (user 1), and what
/// the transition cost: statements sent and rows written.
fn credit_one_job(w: &World, name: &str) -> (u64, u64) {
    let wu = w.submit(name, 1000, 1, 1);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("out"), 0);
    let (statements, written) = (w.db.statements(), w.db.rows_written());
    let rep = w.transition(wu, 1200);
    assert_eq!(rep.results_valid, 1);
    (
        w.db.statements() - statements,
        w.db.rows_written() - written,
    )
}

/// Upstream's `grant_credit` (`sched/credit.cpp`) updates the user's team with
/// the user: the same grant, the same decay. Here that is one more statement in
/// the transition's batch for an account with a team, and none for one without.
#[test]
fn a_grant_goes_to_the_accounts_team_in_one_more_statement() {
    let without = World::new("trivial");
    let (base_statements, base_written) = credit_one_job(&without, "j1");

    let with = World::new("trivial");
    with.db
        .apply(
            "INSERT INTO team (id, create_time, userid, name, name_lc, expavg_time, total_credit) \
             VALUES (7, 1, 1, 'T', 't', 500, 3);\
             UPDATE user SET teamid = 7 WHERE id = 1;",
        )
        .unwrap();
    assert_eq!(with.scalar("SELECT nusers FROM team WHERE id = 7"), 1.0);
    let (statements, written) = credit_one_job(&with, "j1");
    assert_eq!(statements, base_statements + 1);
    // The team's row and its two index entries (`total_credit`, `recent_key`).
    assert!(written > base_written && written <= base_written + 3);

    let credit = 2e9 * 100.0 * 200.0 / 86400e9;
    let user_total = with.scalar("SELECT total_credit FROM user WHERE id = 1");
    assert!((user_total - credit).abs() < 1e-9);
    assert!(
        (with.scalar("SELECT total_credit FROM team WHERE id = 7") - (3.0 + credit)).abs() < 1e-9
    );
    // The same average as the user's, brought up to date from the same time
    // (the team's first sample is at its own `expavg_time`).
    assert!(with.scalar("SELECT expavg_credit FROM team WHERE id = 7") > 0.0);
    assert_eq!(
        with.scalar("SELECT expavg_time FROM team WHERE id = 7"),
        1200.0
    );
    assert!(with.scalar("SELECT recent_key FROM team WHERE id = 7") > -1e8);
    // Nothing else is touched.
    assert_eq!(with.scalar("SELECT nusers FROM team WHERE id = 7"), 1.0);
}

/// An account whose team row is gone is credited as one with no team.
#[test]
fn a_missing_team_costs_nothing() {
    let without = World::new("trivial");
    let (base_statements, _) = credit_one_job(&without, "j1");
    let w = World::new("trivial");
    w.db.apply("UPDATE user SET teamid = 99 WHERE id = 1;")
        .unwrap();
    let (statements, _) = credit_one_job(&w, "j1");
    assert_eq!(statements, base_statements);
}

/// `team_grant_statement` is `update_average` and `recent_key`, in SQL, for the
/// first sample, a sample in the same second, ordinary ones and a long idle time.
#[test]
fn the_teams_average_in_sql_is_update_average() {
    use cb_core::avg::{recent_key, update_average, CREDIT_HALF_LIFE};
    let db = SqliteDb::with_schema().unwrap();
    // (now, work start, credit); team 1 starts with no average, team 2 with one.
    let samples = [
        (1000.0, 900.0, 5.0),
        (1000.0, 900.0, 5.0),
        (1100.0, 1000.0, 3.0),
        (1100.0 + 86400.0 * 3.0, 90000.0, 7.5),
        (1100.0 + 86400.0 * 3.0 + 1.0, 90000.0, 0.25),
        (2.0e8, 1.0e8, 100.0),
        (2.0e8 + 5.0, 1.0e8, 0.0),
    ];
    let starts = [(0.0, 0.0), (4.0, 500.0)];
    for (i, (avg0, time0)) in starts.iter().enumerate() {
        let id = i as i64 + 1;
        block_on(db.run(stmt!(
            "INSERT INTO team (id, create_time, userid, name, name_lc, expavg_credit, expavg_time) \
             VALUES (?, 1, 1, ?, ?, ?, ?)",
            id,
            format!("t{id}"),
            format!("t{id}"),
            *avg0,
            *time0
        )))
        .unwrap();
        let (mut avg, mut time, mut total) = (*avg0, *time0, 0.0);
        for (now, sent, credit) in samples {
            update_average(now, sent, credit, CREDIT_HALF_LIFE, &mut avg, &mut time);
            total += credit;
            block_on(db.run(cb_core::teams::team_grant_statement(id, now, sent, credit))).unwrap();
            let row = block_on(db.run(stmt!(
                "SELECT total_credit, expavg_credit, expavg_time, recent_key FROM team WHERE id = ?",
                id
            )))
            .unwrap()
            .rows
            .remove(0);
            let f = |k: &str| row[k].as_f64().unwrap();
            let close = |a: f64, b: f64| (a - b).abs() <= 1e-9 * b.abs().max(1.0);
            assert!(close(f("total_credit"), total), "{id} {now}");
            assert!(
                close(f("expavg_credit"), avg),
                "{id} {now}: {} vs {avg}",
                f("expavg_credit")
            );
            assert_eq!(f("expavg_time"), time, "{id} {now}");
            assert!(close(f("recent_key"), recent_key(avg, time)), "{id} {now}");
        }
    }
}

/// A transition for a member of a team and another for a member of the same
/// team that commits between the first one's read and its write: the team keeps
/// both samples of its average. (An average computed from the row the first one
/// read would write the first sample over the second.)
struct Race<'a> {
    inner: &'a SqliteDb,
    world: &'a World,
    wu: i64,
    /// The start of the statement whose batch the other transition commits in front of.
    before: &'a str,
    fired: Cell<bool>,
}

#[async_trait(?Send)]
impl Db for Race<'_> {
    async fn batch(&self, stmts: Vec<Stmt>) -> DbResult<Vec<Rows>> {
        if !self.fired.get() && stmts.iter().any(|s| s.sql.starts_with(self.before)) {
            self.fired.set(true);
            self.world.transition(self.wu, 1200);
        }
        self.inner.batch(stmts).await
    }
}

#[test]
fn concurrent_transitions_for_one_team_lose_no_average_sample() {
    use cb_core::avg::{update_average, CREDIT_HALF_LIFE};
    let w = World::new("trivial");
    w.db.apply(
        "INSERT INTO user (id, create_time, email_addr, name, authenticator) VALUES (2, 0, 'v@example.com', 'v', 'auth2');\
         INSERT INTO host (id, create_time, userid) VALUES (4, 0, 2);\
         INSERT INTO host_app_version (host_id, app_version_id, max_jobs_per_day) VALUES (4, 7, 10);\
         INSERT INTO team (id, create_time, userid, name, name_lc, expavg_time, expavg_credit) VALUES (7, 1, 1, 'T', 't', 500, 2);\
         UPDATE user SET teamid = 7;",
    )
    .unwrap();
    let wu_a = w.submit("a", 1000, 1, 1);
    let wu_b = w.submit("b", 1000, 1, 1);
    let (ra, rb) = (w.results(wu_a).remove(0), w.results(wu_b).remove(0));
    w.dispatch(&ra, 1, 1100);
    w.dispatch(&rb, 4, 1100);
    w.db.apply("UPDATE result SET userid = 2 WHERE hostid = 4;")
        .unwrap();
    w.report(&ra, 1200, Some("out"), 0);
    w.report(&rb, 1200, Some("out"), 0);

    let race = Race {
        inner: &w.db,
        world: &w,
        wu: wu_b,
        before: "UPDATE team SET total_credit",
        fired: Cell::new(false),
    };
    let rep = w.transition_on(&race, wu_a, 1200);
    assert!(race.fired.get());
    assert_eq!(rep.results_valid, 1);
    let credit = 2e9 * 100.0 * 200.0 / 86400e9;
    // Both members' credit is in the team, and its average has both samples.
    assert!((w.scalar("SELECT total_credit FROM team WHERE id = 7") - 2.0 * credit).abs() < 1e-9);
    let (mut avg, mut time) = (2.0, 500.0);
    update_average(
        1200.0,
        1100.0,
        credit,
        CREDIT_HALF_LIFE,
        &mut avg,
        &mut time,
    );
    update_average(
        1200.0,
        1100.0,
        credit,
        CREDIT_HALF_LIFE,
        &mut avg,
        &mut time,
    );
    let stored = w.scalar("SELECT expavg_credit FROM team WHERE id = 7");
    assert!(
        (stored - avg).abs() < 1e-9 * avg.max(1.0),
        "{stored} vs {avg}"
    );
    assert_eq!(
        w.scalar("SELECT expavg_time FROM team WHERE id = 7"),
        1200.0
    );
}

/// Two jobs of one account (`hosts` 1 and 2, or both on host 1) are validated in
/// two transitions, the second one committing between the first one's read and its
/// write. The average of `table` must have both samples, as `update_average` gives
/// them one after the other. (An average computed from the row the first one read
/// would write the first sample over the second.)
fn two_transitions_lose_no_sample(table: &str, hosts: [i64; 2]) {
    use cb_core::avg::{recent_key, update_average, CREDIT_HALF_LIFE};
    let w = World::new("trivial");
    w.db.apply(
        "UPDATE user SET expavg_credit = 2, expavg_time = 500 WHERE id = 1;\
         UPDATE host SET expavg_credit = 2, expavg_time = 500;",
    )
    .unwrap();
    let wu_a = w.submit("a", 1000, 1, 1);
    let wu_b = w.submit("b", 1000, 1, 1);
    let (ra, rb) = (w.results(wu_a).remove(0), w.results(wu_b).remove(0));
    w.dispatch(&ra, hosts[0], 1100);
    w.dispatch(&rb, hosts[1], 1100);
    w.report(&ra, 1200, Some("out"), 0);
    w.report(&rb, 1200, Some("out"), 0);

    let race = Race {
        inner: &w.db,
        world: &w,
        wu: wu_b,
        before: if table == "user" {
            "UPDATE user SET total_credit"
        } else {
            "UPDATE host SET total_credit"
        },
        fired: Cell::new(false),
    };
    let rep = w.transition_on(&race, wu_a, 1200);
    assert!(race.fired.get());
    assert_eq!(rep.results_valid, 1);
    let credit = 2e9 * 100.0 * 200.0 / 86400e9;
    let same = hosts[0] == hosts[1];
    let id = if table == "user" { 1 } else { hosts[0] };
    let samples = if table == "user" || same { 2.0 } else { 1.0 };
    let get = |col: &str| w.scalar(&format!("SELECT {col} FROM {table} WHERE id = {id}"));
    assert!((get("total_credit") - samples * credit).abs() < 1e-9);
    assert_eq!(get("valid_results"), samples);
    let (mut avg, mut time) = (2.0, 500.0);
    for _ in 0..samples as usize {
        update_average(
            1200.0,
            1100.0,
            credit,
            CREDIT_HALF_LIFE,
            &mut avg,
            &mut time,
        );
    }
    let stored = get("expavg_credit");
    assert!(
        (stored - avg).abs() < 1e-9 * avg.max(1.0),
        "{table}: {stored} vs {avg}"
    );
    assert_eq!(get("expavg_time"), 1200.0);
    assert!((get("recent_key") - recent_key(avg, time)).abs() < 1e-9);
}

#[test]
fn concurrent_transitions_for_one_user_lose_no_average_sample() {
    two_transitions_lose_no_sample("user", [1, 2]);
}

#[test]
fn concurrent_transitions_for_one_host_lose_no_average_sample() {
    two_transitions_lose_no_sample("host", [1, 1]);
}

/// Two grants to one account in one transition (two computers of it, or two
/// results of one computer) are one statement for the account, whose average is
/// what `update_average` gives for the two samples in turn.
#[test]
fn grants_to_one_row_in_one_statement_are_applied_in_turn() {
    use cb_core::avg::{recent_key, update_average, CREDIT_HALF_LIFE};
    let db = SqliteDb::with_schema().unwrap();
    // (average, time) before; (credit, work start) of the first and the credit of the rest.
    let starts = [(0.0, 0.0), (4.0, 500.0)];
    let firsts = [(5.0, 900.0), (0.0, 900.0)];
    let mut id = 0;
    for (avg0, time0) in starts {
        for (first, start) in firsts {
            for rest in [vec![], vec![3.0], vec![0.0, 2.5, 4.0]] {
                id += 1;
                block_on(db.run(stmt!(
                    "INSERT INTO user (id, create_time, email_addr, name, authenticator, expavg_credit, expavg_time) \
                     VALUES (?, 0, ?, 'x', ?, ?, ?)",
                    id,
                    format!("u{id}@example.com"),
                    format!("a{id}"),
                    avg0,
                    time0
                )))
                .unwrap();
                let now = 1000.0;
                let (mut avg, mut time) = (avg0, time0);
                let mut total = 0.0;
                for c in std::iter::once(first).chain(rest.iter().copied()) {
                    update_average(now, start, c, CREDIT_HALF_LIFE, &mut avg, &mut time);
                    total += c;
                }
                let extra: f64 = rest.iter().sum();
                block_on(db.run(cb_core::avg::grant_statement(
                    "user",
                    id,
                    "total_credit = total_credit + ?",
                    vec![total.into()],
                    now,
                    start,
                    first,
                    extra,
                )))
                .unwrap();
                let row = block_on(db.run(stmt!(
                    "SELECT total_credit, expavg_credit, expavg_time, recent_key FROM user WHERE id = ?",
                    id
                )))
                .unwrap()
                .rows
                .remove(0);
                let f = |k: &str| row[k].as_f64().unwrap();
                let close = |a: f64, b: f64| (a - b).abs() <= 1e-9 * b.abs().max(1.0);
                assert!(close(f("total_credit"), total), "{id}");
                assert!(
                    close(f("expavg_credit"), avg),
                    "{id}: {} vs {avg}",
                    f("expavg_credit")
                );
                assert_eq!(f("expavg_time"), time, "{id}");
                assert!(close(f("recent_key"), recent_key(avg, time)), "{id}");
            }
        }
    }
}

#[test]
fn assimilation_files_carry_their_template_position() {
    // Of the four files only a and the unnamed fourth are stored: the
    // others are listed with `present` false, and every file keeps its
    // template position.
    let w = World::new("trivial");
    let wu = w.submit_job_with(
        JobSpec {
            name: "j20".into(),
            min_quorum: Some(1),
            target_nresults: Some(1),
            ..Default::default()
        },
        FOUR_FILES,
        1000,
    );
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("x"), 0);
    w.files.objects.borrow_mut().clear();
    let outs = cb_core::template::output_files(&rs[0].xml_doc_in);
    put_output(&w, &outs[0].name);
    put_output(&w, &outs[3].name);
    w.transition(wu, 1200);
    let page = ready(&w, AssimilateList::Ready, 0, 0, 10);
    let files = &page.workunits[0].canonical_result.as_ref().unwrap().files;
    let got: Vec<(Option<&str>, usize, bool)> = files
        .iter()
        .map(|f| (f.open_name.as_deref(), f.index, f.present))
        .collect();
    assert_eq!(
        got,
        [
            (Some("a"), 0, true),
            (Some("b"), 1, false),
            (Some("c"), 2, false),
            (None, 3, true)
        ]
    );
    assert_eq!((files[1].nbytes, files[1].md5.as_str()), (0, ""));
    assert_eq!(files[0].name, outs[0].name);
    let json = serde_json::to_value(&page).unwrap();
    assert!(json["workunits"][0]["canonical_result"]["files"][3]["open_name"].is_null());
    assert_eq!(
        json["workunits"][0]["canonical_result"]["files"][1]["present"],
        false
    );
}

#[test]
fn assimilation_list_pages_with_has_more() {
    let w = World::new("trivial");
    let ids: Vec<i64> = (0..3).map(|i| ready_job(&w, &format!("p{i}"))).collect();
    let p1 = ready(&w, AssimilateList::Ready, 0, 0, 2);
    assert_eq!(p1.workunits.len(), 2);
    assert!(p1.has_more);
    assert_eq!(p1.next_after, Some(ids[1]));
    let p2 = ready(&w, AssimilateList::Ready, p1.next_after.unwrap(), 0, 2);
    assert_eq!(p2.workunits.len(), 1);
    assert!(!p2.has_more);
    assert_eq!(p2.next_after, Some(ids[2]));
    // Exactly a page: nothing follows.
    let all = ready(&w, AssimilateList::Ready, 0, 0, 3);
    assert!(!all.has_more);
    let none = ready(&w, AssimilateList::Ready, ids[2], 0, 3);
    assert!(none.workunits.is_empty() && !none.has_more && none.next_after.is_none());
}

#[test]
fn assimilation_list_caps_the_page_at_500_whatever_limit_is_asked() {
    let w = World::new("trivial");
    // 501 workunits ready to assimilate, inserted directly: the listing reads
    // only the workunit rows.
    let stmts: Vec<Stmt> = (1..=501)
        .map(|i| {
            stmt!(
                "INSERT INTO workunit (id, create_time, appid, name, xml_doc, rsc_fpops_est, \
                 rsc_fpops_bound, rsc_memory_bound, rsc_disk_bound, transition_time, delay_bound, \
                 assimilate_state, min_quorum, target_nresults, max_error_results, \
                 max_total_results, max_success_results, result_template) \
                 VALUES (?, 0, 1, ?, '', 1e12, 1e13, 1e8, 1e8, 2147483647, 3600, ?, 1, 1, 3, 3, 1, '')",
                i as i64,
                format!("cap_{i}"),
                ASSIMILATE_READY
            )
        })
        .collect();
    block_on(w.db.batch(stmts)).unwrap();
    let page = ready(&w, AssimilateList::Ready, 0, 0, 1000);
    assert_eq!(page.workunits.len(), 500);
    assert!(page.has_more);
    assert_eq!(page.next_after, Some(page.workunits[499].id));
    assert_eq!(page.next_after, Some(500));
    let rest = ready(&w, AssimilateList::Ready, 500, 0, 1000);
    assert_eq!(rest.workunits.len(), 1);
    assert!(!rest.has_more);
}

#[test]
fn an_acknowledged_workunit_can_be_listed_and_reopened_until_deletion_starts() {
    let w = World::new("trivial");
    let wu = ready_job(&w, "r1");
    let other = ready_job(&w, "r2");
    // Not acknowledged yet: not in the done list, and nothing to re-open.
    assert!(ready(&w, AssimilateList::Done, 0, 0, 10)
        .workunits
        .is_empty());
    assert!(block_on(reopen_assimilation(&w.db, &[wu], 1350))
        .unwrap()
        .is_empty());
    assert_eq!(
        block_on(acknowledge_assimilation(&w.db, &[wu], 1300)).unwrap(),
        vec![wu]
    );
    w.transition(wu, 1300);

    let done = ready(&w, AssimilateList::Done, 0, 0, 10);
    assert_eq!(done.workunits.len(), 1);
    assert_eq!(done.workunits[0].id, wu);
    assert_eq!(
        done.workunits[0]
            .canonical_result
            .as_ref()
            .unwrap()
            .files
            .len(),
        1
    );
    // `since` filters on the last change; the ready list does not take it.
    assert_eq!(
        ready(&w, AssimilateList::Done, 0, 1300, 10).workunits.len(),
        1
    );
    assert!(ready(&w, AssimilateList::Done, 0, 1301, 10)
        .workunits
        .is_empty());
    assert_eq!(
        ready(&w, AssimilateList::Ready, 0, 99999, 10).workunits[0].id,
        other
    );

    let rev = w.wu(wu).rev;
    assert_eq!(
        block_on(reopen_assimilation(&w.db, &[wu, other, 9999], 1400)).unwrap(),
        vec![wu]
    );
    let row = w.wu(wu);
    assert_eq!(row.assimilate_state, ASSIMILATE_READY);
    assert_eq!(row.transition_time, 1400);
    assert_eq!(row.rev, rev + 1);
    // A repeat changes nothing.
    assert!(block_on(reopen_assimilation(&w.db, &[wu], 1401))
        .unwrap()
        .is_empty());
    assert_eq!(w.wu(wu).rev, rev + 1);
    let ids: Vec<i64> = ready(&w, AssimilateList::Ready, 0, 0, 10)
        .workunits
        .iter()
        .map(|x| x.id)
        .collect();
    assert_eq!(ids, [wu, other]);

    // The acknowledgement that follows puts the delete schedule back: the
    // delay counts from the last returned result, not from the re-opening.
    block_on(acknowledge_assimilation(&w.db, &[wu], 1500)).unwrap();
    let rep = w.transition(wu, 1500);
    assert_eq!(rep.files_deleted, 0);
    assert_eq!(rep.transition_time, 1200 + 3600);
    assert_eq!(w.files.objects.borrow().len(), 2);
    // Once the deletion is scheduled the files are as good as gone: the
    // workunit leaves the done list and cannot be re-opened.
    w.transition(wu, 4800);
    assert_eq!(w.wu(wu).file_delete_state, FILE_DELETE_READY);
    assert!(ready(&w, AssimilateList::Done, 0, 0, 10)
        .workunits
        .is_empty());
    assert!(block_on(reopen_assimilation(&w.db, &[wu], 4801))
        .unwrap()
        .is_empty());
    assert_eq!(w.wu(wu).assimilate_state, ASSIMILATE_DONE);
    // And after the files are deleted.
    w.transition(wu, 4800);
    assert_eq!(w.wu(wu).file_delete_state, FILE_DELETE_DONE);
    assert!(block_on(reopen_assimilation(&w.db, &[wu], 4900))
        .unwrap()
        .is_empty());
    assert_eq!(w.wu(wu).assimilate_state, ASSIMILATE_DONE);
}

#[test]
fn a_reopened_workunit_is_not_taken_by_the_purge() {
    let w = World::new("trivial");
    let wu = ready_job(&w, "r3");
    // A later workunit, so that this one is not the highest.
    let _later = ready_job(&w, "r4");
    block_on(acknowledge_assimilation(&w.db, &[wu], 1300)).unwrap();
    w.transition(wu, 1300);
    assert_eq!(
        block_on(reopen_assimilation(&w.db, &[wu], 1400)).unwrap(),
        vec![wu]
    );
    let mut config = w.config.clone();
    config.purge_days = 1.0;
    let plan = block_on(plan_purge(&w.db, &config, 1400 + 10 * 86400, 10)).unwrap();
    assert!(
        plan.is_none(),
        "a workunit whose files are kept is not purged"
    );
}

fn webhook_world() -> World {
    let w = World::new("webhook");
    block_on(w.db.run(stmt!(
        "UPDATE app SET validator_url = 'https://v.example/check' WHERE id = 1"
    )))
    .unwrap();
    w
}

fn put_all_outputs(w: &World, r: &JobResult) {
    for f in cb_core::template::output_files(&r.xml_doc_in) {
        put_output(w, &f.name);
    }
}

#[test]
fn webhook_check_set_request_and_credit_override() {
    let w = webhook_world();
    let wu = w.submit_job_with(
        JobSpec {
            name: "w1".into(),
            min_quorum: Some(2),
            target_nresults: Some(2),
            batch: Some(5),
            ..Default::default()
        },
        FOUR_FILES,
        1000,
    );
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.dispatch(&rs[1], 2, 1100);
    for r in &rs {
        w.report(r, 1200, Some("x"), 0);
        put_all_outputs(&w, r);
    }
    // The optional b is stored by neither result, so the positions have a gap.
    for r in &rs {
        let outs = cb_core::template::output_files(&r.xml_doc_in);
        w.files
            .objects
            .borrow_mut()
            .remove(&(FileKind::Upload, outs[1].name.clone()));
    }
    *w.hook.reply.borrow_mut() = Some(serde_json::json!({
        "results": [
            {"id": rs[0].id, "fingerprint": "f", "credit": 7.5},
            {"id": rs[1].id, "fingerprint": "f"},
        ]
    }));
    let rev = w.wu(wu).rev;
    w.transition(wu, 1300);
    let calls = w.hook.calls.borrow();
    assert_eq!(calls.len(), 1);
    let c = &calls[0];
    assert_eq!(c["mode"], "check_set");
    assert_eq!(c["call_id"], format!("wu{wu}-rev{rev}-check_set"));
    assert!(c["canonical_result_id"].is_null());
    assert_eq!(c["workunit"]["id"], wu);
    assert_eq!(c["workunit"]["name"], "w1");
    assert_eq!(c["workunit"]["app"], "a");
    assert_eq!(c["workunit"]["batch"], 5);
    assert_eq!(c["workunit"]["min_quorum"], 2);
    assert_eq!(c["results"].as_array().unwrap().len(), 2);
    assert_eq!(c["results"][0]["id"], rs[0].id);
    assert_eq!(c["results"][0]["canonical"], false);
    let files = c["results"][0]["files"].as_array().unwrap();
    let shape: Vec<(String, i64)> = files
        .iter()
        .map(|f| {
            (
                f["open_name"].as_str().unwrap_or("-").to_string(),
                f["index"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        shape,
        [
            ("a".to_string(), 0),
            ("c".to_string(), 2),
            ("-".to_string(), 3)
        ]
    );
    assert_eq!(files[0]["md5"], "m");
    assert_eq!(files[0]["nbytes"], 1);
    drop(calls);

    let after = w.results(wu);
    assert_eq!(after[0].validate_state, VALIDATE_STATE_VALID);
    assert_eq!(after[0].granted_credit, 7.5);
    // The one that gave no credit gets the computed credit.
    let computed = 2e9 * 100.0 * 200.0 / 86400e9;
    assert!((after[1].granted_credit - computed).abs() < 1e-9);
    // The first result is the canonical one, so its credit is the workunit's.
    assert_eq!(w.wu(wu).canonical_resultid, rs[0].id);
    assert_eq!(w.wu(wu).canonical_credit, 7.5);
    assert!((w.scalar("SELECT total_credit FROM host WHERE id = 1") - 7.5).abs() < 1e-9);
}

#[test]
fn webhook_check_pair_names_the_canonical_result() {
    let w = webhook_world();
    let wu = w.submit("w2", 1000, 1, 2);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.dispatch(&rs[1], 2, 1100);
    w.report(&rs[0], 1200, Some("x"), 0);
    *w.hook.reply.borrow_mut() = Some(serde_json::json!({
        "results": [{"id": rs[0].id, "fingerprint": "f"}]
    }));
    w.transition(wu, 1200);
    assert_eq!(w.wu(wu).canonical_resultid, rs[0].id);
    {
        let calls = w.hook.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["mode"], "check_set");
        assert!(calls[0]["canonical_result_id"].is_null());
    }

    w.report(&rs[1], 1300, Some("x"), 0);
    *w.hook.reply.borrow_mut() = Some(serde_json::json!({
        "results": [
            {"id": rs[1].id, "fingerprint": "f", "credit": 3.0},
            {"id": rs[0].id, "fingerprint": "f"},
        ]
    }));
    let rev = w.wu(wu).rev;
    w.transition(wu, 1300);
    let calls = w.hook.calls.borrow();
    assert_eq!(calls.len(), 2);
    let c = &calls[1];
    assert_eq!(c["mode"], "check_pair");
    assert_eq!(c["call_id"], format!("wu{wu}-rev{rev}-check_pair"));
    assert_eq!(c["canonical_result_id"], rs[0].id);
    let flags: Vec<(i64, bool)> = c["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["id"].as_i64().unwrap(), r["canonical"].as_bool().unwrap()))
        .collect();
    assert_eq!(flags, [(rs[1].id, false), (rs[0].id, true)]);
    drop(calls);
    let after = w.results(wu);
    assert_eq!(after[1].validate_state, VALIDATE_STATE_VALID);
    assert_eq!(after[1].granted_credit, 3.0);
    // The canonical result keeps what it was granted.
    assert_eq!(after[0].granted_credit, w.wu(wu).canonical_credit);
}

#[test]
fn webhook_credit_override_is_validated_and_the_old_reply_still_works() {
    let computed = 2e9 * 100.0 * 200.0 / 86400e9;
    // (reply credit, credit granted)
    for (asked, granted) in [
        (None, computed),
        (Some(-1.0), computed),
        (Some(0.0), 0.0),
        (Some(1e30), 50.0),
        (Some(12.0), 12.0),
    ] {
        let mut w = webhook_world();
        w.config.max_granted_credit = 50.0;
        let wu = w.submit("w3", 1000, 1, 1);
        let rs = w.results(wu);
        w.dispatch(&rs[0], 1, 1100);
        w.report(&rs[0], 1200, Some("x"), 0);
        let mut answer = serde_json::json!({"id": rs[0].id, "fingerprint": "f"});
        if let Some(c) = asked {
            answer["credit"] = c.into();
        }
        *w.hook.reply.borrow_mut() = Some(serde_json::json!({ "results": [answer] }));
        w.transition(wu, 1200);
        let got = w.results(wu)[0].granted_credit;
        assert!((got - granted).abs() < 1e-9, "asked {asked:?}: {got}");
        assert_eq!(w.wu(wu).canonical_credit, got);
    }
}

#[test]
fn a_failed_webhook_call_waits_the_fixed_retry_delay() {
    let w = webhook_world();
    let wu = w.submit("w4", 1000, 1, 1);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("x"), 0);
    // No reply: the call fails. The workunit stays unvalidated and comes back
    // after 600 seconds, and again after 600 more, with no back-off.
    let rep = w.transition(wu, 1200);
    assert_eq!(rep.canonical_resultid, 0);
    assert_eq!(rep.transition_time, 1200 + 600);
    let rep = w.transition(wu, 1800);
    assert_eq!(rep.transition_time, 1800 + 600);
    let calls = w.hook.calls.borrow();
    assert_eq!(calls.len(), 2);
    // The workunit was written between the calls, so the IDs differ.
    assert_ne!(calls[0]["call_id"], calls[1]["call_id"]);
}

#[test]
fn reopening_keeps_a_running_replica_on_the_schedule_and_reserves_no_deletion() {
    let w = World::new("trivial");
    let wu = w.submit("r5", 1000, 1, 2);
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.dispatch(&rs[1], 2, 1100);
    w.report(&rs[0], 1200, Some("out"), 0);
    w.transition(wu, 1200);
    assert_eq!(w.wu(wu).assimilate_state, ASSIMILATE_READY);
    block_on(acknowledge_assimilation(&w.db, &[wu], 1300)).unwrap();
    w.transition(wu, 1300);
    // The second replica is still out, due at 1100 + 3600.
    assert_eq!(
        block_on(reopen_assimilation(&w.db, &[wu], 1400)).unwrap(),
        vec![wu]
    );
    // The sweep picks it up at once, not never.
    assert_eq!(block_on(due_workunits(&w.db, 1400, 10)).unwrap(), vec![wu]);
    // The pass keeps the replica's deadline as the next look.
    let rep = w.transition(wu, 1500);
    assert_eq!(rep.files_deleted, 0);
    assert_eq!(rep.transition_time, 1100 + 3600);
    // Long after the delete delay, with the replica timed out: assimilation
    // is still ready, so the pass reserves no deletion and keeps the
    // canonical result's output.
    let rep = w.transition(wu, 9000);
    assert_eq!(rep.files_deleted, 0);
    let row = w.wu(wu);
    assert_eq!(row.assimilate_state, ASSIMILATE_READY);
    assert_eq!(row.file_delete_state, FILE_DELETE_INIT);
    assert_eq!(w.results(wu)[0].file_delete_state, FILE_DELETE_INIT);
    assert_eq!(w.files.objects.borrow().len(), 1);
}

#[test]
fn an_unusable_credit_value_does_not_cost_the_reply_its_verdicts() {
    let computed = 2e9 * 100.0 * 200.0 / 86400e9;
    for bad in [
        serde_json::json!("unknown"),
        serde_json::json!(true),
        serde_json::json!({"x": 1}),
        serde_json::json!([1]),
        serde_json::Value::Null,
    ] {
        let w = webhook_world();
        let wu = w.submit("w5", 1000, 1, 1);
        let rs = w.results(wu);
        w.dispatch(&rs[0], 1, 1100);
        w.report(&rs[0], 1200, Some("x"), 0);
        *w.hook.reply.borrow_mut() = Some(serde_json::json!({
            "results": [{"id": rs[0].id, "fingerprint": "f", "credit": bad}]
        }));
        w.transition(wu, 1200);
        assert_eq!(w.wu(wu).canonical_resultid, rs[0].id, "{bad}");
        assert!((w.results(wu)[0].granted_credit - computed).abs() < 1e-9);
    }
}

#[test]
fn assimilation_list_without_an_app_names_the_app_of_each_workunit() {
    let w = World::new("trivial");
    let wu = ready_job(&w, "p1");
    let all = block_on(ready_to_assimilate(
        &w.db,
        &w.files,
        None,
        AssimilateList::Ready,
        0,
        0,
        10,
    ))
    .unwrap();
    assert_eq!(all.workunits.len(), 1);
    assert_eq!(
        (all.workunits[0].id, all.workunits[0].app.as_str()),
        (wu, "a")
    );
    let json = serde_json::to_value(&all).unwrap();
    assert_eq!(json["workunits"][0]["batch"], 0);
    assert!(json["workunits"][0]["batch"].is_i64());
    let other = block_on(ready_to_assimilate(
        &w.db,
        &w.files,
        Some("no_such_app"),
        AssimilateList::Ready,
        0,
        0,
        10,
    ))
    .unwrap();
    assert!(other.workunits.is_empty());
}

#[test]
fn acknowledgement_tells_repeats_and_unknown_ids_apart() {
    let w = World::new("trivial");
    let wu = ready_job(&w, "k1");
    let unsent = w.submit("k2", 1000, 1, 1);
    let first = block_on(acknowledge_assimilation_report(
        &w.db,
        &[wu, wu, unsent, 987654],
        1300,
    ))
    .unwrap();
    assert_eq!(first.acknowledged, vec![wu]);
    assert!(first.already_acked.is_empty());
    assert_eq!(first.not_ready, vec![unsent]);
    assert_eq!(first.unknown, vec![987654]);
    let again = block_on(acknowledge_assimilation_report(&w.db, &[wu, 987654], 1301)).unwrap();
    assert!(again.acknowledged.is_empty());
    assert_eq!(again.already_acked, vec![wu]);
    assert_eq!(again.unknown, vec![987654]);
    let empty = block_on(acknowledge_assimilation_report(&w.db, &[], 1301)).unwrap();
    assert_eq!(empty, Default::default());
}

#[test]
fn assimilation_list_across_two_apps_keeps_id_order_and_filters() {
    let w = World::new("trivial");
    let ids: Vec<i64> = (0..4).map(|i| ready_job(&w, &format!("m{i}"))).collect();
    // Move the second and fourth workunits to another app, so the IDs of
    // the two apps interleave.
    block_on(w.db.batch(vec![
        stmt!("INSERT INTO app (id, create_time, name, user_friendly_name, validator, target_nresults) VALUES (2, 0, 'b', 'B', 'trivial', 2)"),
        stmt!("UPDATE workunit SET appid = 2 WHERE id IN (?, ?)", ids[1], ids[3]),
    ]))
    .unwrap();
    let page = |app: Option<&str>, after: i64, limit: i64| {
        block_on(ready_to_assimilate(
            &w.db,
            &w.files,
            app,
            AssimilateList::Ready,
            after,
            0,
            limit,
        ))
        .unwrap()
    };
    // No app: both apps, in ID order, across pages of two.
    let mut seen = Vec::new();
    let mut after = 0;
    loop {
        let p = page(None, after, 2);
        seen.extend(p.workunits.iter().map(|x| (x.id, x.app.clone())));
        if !p.has_more {
            break;
        }
        after = p.next_after.unwrap();
    }
    let want: Vec<(i64, String)> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| (*id, if i % 2 == 0 { "a" } else { "b" }.to_string()))
        .collect();
    assert_eq!(seen, want);
    // Each app alone excludes the other.
    let a: Vec<i64> = page(Some("a"), 0, 10)
        .workunits
        .iter()
        .map(|x| x.id)
        .collect();
    let b: Vec<i64> = page(Some("b"), 0, 10)
        .workunits
        .iter()
        .map(|x| x.id)
        .collect();
    assert_eq!(a, vec![ids[0], ids[2]]);
    assert_eq!(b, vec![ids[1], ids[3]]);
}

// Pairwise webhook replies: stock `check_set` and `check_pair` semantics.

/// A webhook workunit with `n` results, all dispatched and reported with
/// output, ready for a `check_set` call at time 1300.
fn pairwise_set(name: &str, quorum: i32, n: i32) -> (World, i64, Vec<JobResult>) {
    let w = webhook_world();
    let wu = w.submit(name, 1000, quorum, n);
    let rs = w.results(wu);
    assert_eq!(rs.len() as i32, n);
    for (k, r) in rs.iter().enumerate() {
        w.dispatch(r, k as i64 + 1, 1100);
        w.report(r, 1200, Some("x"), 0);
    }
    (w, wu, rs)
}

/// A reply in the pairwise form: one entry per result, no fingerprints.
fn pairwise_reply(rs: &[JobResult], pairs: &[(usize, usize)]) -> serde_json::Value {
    serde_json::json!({
        "results": rs.iter().map(|r| serde_json::json!({"id": r.id})).collect::<Vec<_>>(),
        "matches": pairs.iter().map(|&(a, b)| [rs[a].id, rs[b].id]).collect::<Vec<_>>(),
    })
}

fn states(w: &World, wu: i64) -> Vec<i32> {
    w.results(wu).iter().map(|r| r.validate_state).collect()
}

#[test]
fn pairwise_non_transitive_triple_takes_the_first_result_with_enough_matches() {
    // A~B and B~C but A!~C. With quorum 2 or 3 a result needs 2 matches
    // (itself included). Stock check_set tries results in order, so A is the
    // canonical result although B matches more; C does not match A.
    for quorum in [2, 3] {
        let (w, wu, rs) = pairwise_set("p1", quorum, 3);
        *w.hook.reply.borrow_mut() = Some(pairwise_reply(&rs, &[(0, 1), (1, 2)]));
        w.transition(wu, 1300);
        assert_eq!(w.wu(wu).canonical_resultid, rs[0].id, "quorum {quorum}");
        assert_eq!(
            states(&w, wu),
            [
                VALIDATE_STATE_VALID,
                VALIDATE_STATE_VALID,
                VALIDATE_STATE_INVALID
            ],
            "quorum {quorum}"
        );
    }
}

#[test]
fn pairwise_pair_order_and_direction_do_not_matter() {
    let (w, wu, rs) = pairwise_set("p2", 2, 3);
    // Listed as (B,A) and (C,B), the later pair first.
    *w.hook.reply.borrow_mut() = Some(pairwise_reply(&rs, &[(2, 1), (1, 0)]));
    w.transition(wu, 1300);
    assert_eq!(w.wu(wu).canonical_resultid, rs[0].id);
}

#[test]
fn pairwise_needs_a_candidate_with_min_valid_matches() {
    // Quorum 4 needs 3 matching results. Only B matches everything.
    let (w, wu, rs) = pairwise_set("p3", 4, 4);
    *w.hook.reply.borrow_mut() = Some(pairwise_reply(&rs, &[(0, 1), (1, 2), (1, 3)]));
    w.transition(wu, 1300);
    assert_eq!(w.wu(wu).canonical_resultid, rs[1].id);
    assert_eq!(states(&w, wu), [VALIDATE_STATE_VALID; 4]);

    // No candidate has 3: no canonical result, the results are inconclusive
    // and one more is asked for, as with fingerprints that split.
    let (w, wu, rs) = pairwise_set("p3b", 4, 4);
    *w.hook.reply.borrow_mut() = Some(pairwise_reply(&rs, &[(0, 1), (2, 3)]));
    w.transition(wu, 1300);
    assert_eq!(w.wu(wu).canonical_resultid, 0);
    // The replacement result the transitioner creates is not validated yet.
    assert_eq!(states(&w, wu)[..4], [VALIDATE_STATE_INCONCLUSIVE; 4]);
    assert_eq!(w.wu(wu).target_nresults, 5);
}

#[test]
fn pairwise_invalid_result_is_left_out_of_the_matching() {
    // A is a validate error, so its pairs count for nothing: B~C is the only
    // pair that can reach 2 matches.
    let (w, wu, rs) = pairwise_set("p4", 2, 3);
    let mut reply = pairwise_reply(&rs, &[(0, 1), (1, 2)]);
    reply["results"][0]["invalid"] = true.into();
    *w.hook.reply.borrow_mut() = Some(reply);
    w.transition(wu, 1300);
    assert_eq!(w.wu(wu).canonical_resultid, rs[1].id);
    let after = w.results(wu);
    assert_eq!(after[0].outcome, RESULT_OUTCOME_VALIDATE_ERROR);
    assert_eq!(after[0].validate_state, VALIDATE_STATE_INVALID);
    assert_eq!(after[1].validate_state, VALIDATE_STATE_VALID);
    assert_eq!(after[2].validate_state, VALIDATE_STATE_VALID);
}

#[test]
fn pairwise_retry_verdict_asks_again_later() {
    let (w, wu, rs) = pairwise_set("p5", 2, 3);
    let mut reply = pairwise_reply(&rs, &[(0, 1)]);
    reply["results"][2]["retry"] = true.into();
    *w.hook.reply.borrow_mut() = Some(reply);
    let rep = w.transition(wu, 1300);
    assert_eq!(w.wu(wu).canonical_resultid, 0);
    assert_eq!(rep.transition_time, 1300 + 600);
}

#[test]
fn pairwise_check_pair_compares_the_late_result_with_the_canonical_one() {
    for (pairs, expect) in [
        (vec![(1, 0)], VALIDATE_STATE_VALID),
        (vec![], VALIDATE_STATE_INVALID),
    ] {
        let w = webhook_world();
        let wu = w.submit("p6", 1000, 1, 2);
        let rs = w.results(wu);
        w.dispatch(&rs[0], 1, 1100);
        w.dispatch(&rs[1], 2, 1100);
        w.report(&rs[0], 1200, Some("x"), 0);
        // Quorum 1: the result alone is canonical; with no other result there
        // is nothing to pair, so the empty list is a pairwise reply.
        *w.hook.reply.borrow_mut() = Some(pairwise_reply(&rs[..1], &[]));
        w.transition(wu, 1200);
        assert_eq!(w.wu(wu).canonical_resultid, rs[0].id);

        w.report(&rs[1], 1300, Some("x"), 0);
        // A pair between the late result and the canonical one decides; the
        // order inside the pair is free.
        *w.hook.reply.borrow_mut() = Some(pairwise_reply(&rs, &pairs));
        w.transition(wu, 1300);
        {
            let calls = w.hook.calls.borrow();
            assert_eq!(calls[1]["mode"], "check_pair");
            assert_eq!(calls[1]["canonical_result_id"], rs[0].id);
        }
        assert_eq!(w.wu(wu).canonical_resultid, rs[0].id);
        assert_eq!(states(&w, wu)[1], expect);
    }
}

#[test]
fn pairwise_check_pair_ignores_pairs_between_late_results() {
    // Stock check_pair compares each late result only with the canonical one.
    let w = webhook_world();
    let wu = w.submit("p7", 1000, 1, 3);
    let rs = w.results(wu);
    for (k, r) in rs.iter().enumerate() {
        w.dispatch(r, k as i64 + 1, 1100);
    }
    w.report(&rs[0], 1200, Some("x"), 0);
    *w.hook.reply.borrow_mut() = Some(pairwise_reply(&rs[..1], &[]));
    w.transition(wu, 1200);
    w.report(&rs[1], 1300, Some("x"), 0);
    w.report(&rs[2], 1300, Some("x"), 0);
    *w.hook.reply.borrow_mut() = Some(pairwise_reply(&rs, &[(1, 2), (2, 0)]));
    w.transition(wu, 1300);
    assert_eq!(
        states(&w, wu),
        [
            VALIDATE_STATE_VALID,
            VALIDATE_STATE_INVALID,
            VALIDATE_STATE_VALID
        ]
    );
}

/// A reply the server rejects counts as a failed call: nothing is decided and
/// the workunit comes back after the fixed delay.
fn assert_rejected(name: &str, reply: impl FnOnce(&[JobResult]) -> serde_json::Value) {
    let (w, wu, rs) = pairwise_set(name, 2, 3);
    *w.hook.reply.borrow_mut() = Some(reply(&rs));
    let rep = w.transition(wu, 1300);
    assert_eq!(w.wu(wu).canonical_resultid, 0, "{name}");
    assert_eq!(states(&w, wu), [VALIDATE_STATE_INIT; 3], "{name}");
    assert_eq!(rep.transition_time, 1300 + 600, "{name}");
}

#[test]
fn pairwise_rejects_oversize_and_malformed_pair_lists() {
    use cb_core::pipeline::MAX_WEBHOOK_PAIRS;
    let many = |rs: &[JobResult], n: usize| {
        let mut r = pairwise_reply(rs, &[]);
        r["matches"] = (0..n)
            .map(|_| serde_json::json!([rs[0].id, rs[1].id]))
            .collect();
        r
    };
    assert_rejected("r1", |rs| many(rs, MAX_WEBHOOK_PAIRS + 1));
    assert_rejected("r2", |rs| {
        let mut r = pairwise_reply(rs, &[]);
        r["matches"] = serde_json::json!([[rs[0].id, rs[0].id]]);
        r
    });
    for (k, bad) in [
        serde_json::json!([[1, 2, 3]]),
        serde_json::json!([[1]]),
        serde_json::json!(["a", "b"]),
        serde_json::json!([[1, "x"]]),
        serde_json::json!({"a": 1}),
        serde_json::json!(7),
    ]
    .into_iter()
    .enumerate()
    {
        assert_rejected(&format!("r3-{k}"), |rs| {
            let mut r = pairwise_reply(rs, &[]);
            r["matches"] = bad;
            r
        });
    }
    // Exactly at the cap is accepted (the pairs repeat; repeats are one pair).
    let (w, wu, rs) = pairwise_set("r4", 2, 3);
    *w.hook.reply.borrow_mut() = Some(many(&rs, MAX_WEBHOOK_PAIRS));
    w.transition(wu, 1300);
    assert_eq!(w.wu(wu).canonical_resultid, rs[0].id);
}

#[test]
fn pairwise_rejects_ids_the_request_did_not_name() {
    assert_rejected("i1", |rs| {
        let mut r = pairwise_reply(rs, &[(0, 1)]);
        r["matches"] = serde_json::json!([[rs[0].id, 999_999]]);
        r
    });
    // A result of the workunit that was not in this request is also unknown:
    // here the third result is not in the request because it is not reported.
    let w = webhook_world();
    let wu = w.submit("i2", 1000, 2, 3);
    let rs = w.results(wu);
    for (k, r) in rs.iter().enumerate() {
        w.dispatch(r, k as i64 + 1, 1100);
    }
    w.report(&rs[0], 1200, Some("x"), 0);
    w.report(&rs[1], 1200, Some("x"), 0);
    let mut r = pairwise_reply(&rs[..2], &[]);
    r["matches"] = serde_json::json!([[rs[0].id, rs[2].id]]);
    *w.hook.reply.borrow_mut() = Some(r);
    w.transition(wu, 1300);
    assert_eq!(w.wu(wu).canonical_resultid, 0);
    assert_eq!(states(&w, wu)[0], VALIDATE_STATE_INIT);
}

#[test]
fn pairwise_and_fingerprints_in_one_reply_are_rejected() {
    assert_rejected("m1", |rs| {
        let mut r = pairwise_reply(rs, &[(0, 1)]);
        r["results"][0]["fingerprint"] = "f".into();
        r
    });
    // An empty list still selects the pairwise form, so it is also mixed.
    assert_rejected("m2", |rs| {
        let mut r = pairwise_reply(rs, &[]);
        r["results"][1]["fingerprint"] = "f".into();
        r
    });
}

#[test]
fn fingerprint_replies_are_unchanged_by_the_pairwise_form() {
    // `matches` absent or null: fingerprints decide, transitively, as before.
    for null in [false, true] {
        let (w, wu, rs) = pairwise_set("f1", 2, 3);
        let mut reply = serde_json::json!({"results": [
            {"id": rs[0].id, "fingerprint": "f"},
            {"id": rs[1].id, "fingerprint": "f"},
            {"id": rs[2].id, "fingerprint": "g"},
        ]});
        if null {
            reply["matches"] = serde_json::Value::Null;
        }
        *w.hook.reply.borrow_mut() = Some(reply);
        w.transition(wu, 1300);
        assert_eq!(w.wu(wu).canonical_resultid, rs[0].id);
        assert_eq!(
            states(&w, wu),
            [
                VALIDATE_STATE_VALID,
                VALIDATE_STATE_VALID,
                VALIDATE_STATE_INVALID
            ]
        );
    }
    // An entry with no fingerprint and no flag is still no answer.
    let (w, wu, rs) = pairwise_set("f2", 2, 3);
    *w.hook.reply.borrow_mut() = Some(serde_json::json!({"results": [
        {"id": rs[0].id, "fingerprint": "f"},
        {"id": rs[1].id, "fingerprint": "f"},
        {"id": rs[2].id},
    ]}));
    let rep = w.transition(wu, 1300);
    assert_eq!(w.wu(wu).canonical_resultid, 0);
    assert_eq!(rep.transition_time, 1300 + 600);
}

#[test]
fn a_retry_verdict_commits_no_comparison_result_and_the_next_call_decides() {
    // Quorum 2, A B C readable, D asks for a retry, only A~B listed. C must
    // not be marked invalid on this incomplete set. Same for fingerprints.
    for pairwise in [true, false] {
        let (w, wu, rs) = pairwise_set("rt", 2, 4);
        let mut reply = if pairwise {
            pairwise_reply(&rs, &[(0, 1)])
        } else {
            serde_json::json!({"results": [
                {"id": rs[0].id, "fingerprint": "f"},
                {"id": rs[1].id, "fingerprint": "f"},
                {"id": rs[2].id, "fingerprint": "g"},
                {"id": rs[3].id, "fingerprint": "g"},
            ]})
        };
        reply["results"][3] = serde_json::json!({"id": rs[3].id, "retry": true});
        *w.hook.reply.borrow_mut() = Some(reply);
        let rep = w.transition(wu, 1300);
        assert_eq!(w.wu(wu).canonical_resultid, 0, "pairwise {pairwise}");
        assert_eq!(
            states(&w, wu),
            [VALIDATE_STATE_INIT; 4],
            "pairwise {pairwise}"
        );
        assert_eq!(rep.transition_time, 1300 + 600);

        // The retry: D is readable and every result matches.
        let reply = if pairwise {
            pairwise_reply(&rs, &[(0, 1), (0, 2), (0, 3), (1, 2), (1, 3), (2, 3)])
        } else {
            serde_json::json!({"results": rs.iter()
                .map(|r| serde_json::json!({"id": r.id, "fingerprint": "f"}))
                .collect::<Vec<_>>()})
        };
        *w.hook.reply.borrow_mut() = Some(reply);
        w.transition(wu, 1300 + 600);
        assert_eq!(w.wu(wu).canonical_resultid, rs[0].id, "pairwise {pairwise}");
        assert_eq!(
            states(&w, wu),
            [VALIDATE_STATE_VALID; 4],
            "pairwise {pairwise}"
        );
    }
}

/// A results bucket that copies from the world's project bucket and records
/// the order of its writes.
#[derive(Default)]
struct Store {
    objects: RefCell<HashMap<String, FileStat>>,
    /// The ledgers, parsed, by key.
    ledgers: RefCell<HashMap<String, serde_json::Value>>,
    /// Every `put`, raw, by key (ledgers and the cursor).
    blobs: RefCell<HashMap<String, Vec<u8>>>,
    writes: RefCell<Vec<String>>,
    /// The MD5 the next copies come out with, standing for a bad copy.
    corrupt: Cell<bool>,
    fail: Cell<bool>,
}

struct Export<'a> {
    w: &'a World,
    store: &'a Store,
}

#[async_trait(?Send)]
impl cb_core::export::ResultStore for Export<'_> {
    async fn copy_output(&self, name: &str, key: &str, _md5: &str) -> CoreResult<Option<FileStat>> {
        if self.store.fail.get() {
            return Err(CoreError::Files("down".into()));
        }
        let Some(mut stat) = self
            .w
            .files
            .objects
            .borrow()
            .get(&(FileKind::Upload, name.to_string()))
            .cloned()
        else {
            return Ok(None);
        };
        if self.store.corrupt.get() {
            stat.md5 = "00000000000000000000000000000000".into();
        }
        self.store
            .objects
            .borrow_mut()
            .insert(key.to_string(), stat.clone());
        self.store.writes.borrow_mut().push(key.to_string());
        Ok(Some(stat))
    }

    async fn put(&self, key: &str, bytes: Vec<u8>) -> CoreResult<()> {
        if self.store.fail.get() {
            return Err(CoreError::Files("down".into()));
        }
        if key.starts_with("ready/") {
            self.store
                .ledgers
                .borrow_mut()
                .insert(key.to_string(), serde_json::from_slice(&bytes).unwrap());
        }
        self.store.blobs.borrow_mut().insert(key.to_string(), bytes);
        self.store.writes.borrow_mut().push(key.to_string());
        Ok(())
    }

    async fn get(&self, key: &str) -> CoreResult<Option<Vec<u8>>> {
        Ok(self.store.blobs.borrow().get(key).cloned())
    }
}

/// One pass from the oldest, as run `r1`.
fn export(w: &World, store: &Store, limit: i64, now: i64) -> cb_core::export::ExportReport {
    export_run(w, store, Default::default(), limit, now, "r1")
}

fn export_run(
    w: &World,
    store: &Store,
    cursor: cb_core::export::Cursor,
    limit: i64,
    now: i64,
    run: &str,
) -> cb_core::export::ExportReport {
    block_on(cb_core::export::export_pass(
        &w.db,
        &w.files,
        &Export { w, store },
        cursor,
        limit,
        now,
        run,
    ))
    .unwrap()
}

#[test]
fn export_copies_outputs_then_writes_the_ledger_then_acknowledges() {
    let w = World::new("trivial");
    let wu = w.submit_job_with(
        JobSpec {
            name: "e1".into(),
            min_quorum: Some(1),
            target_nresults: Some(1),
            ..Default::default()
        },
        FOUR_FILES,
        1000,
    );
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("x"), 0);
    w.files.objects.borrow_mut().clear();
    let outs = cb_core::template::output_files(&rs[0].xml_doc_in);
    put_output(&w, &outs[0].name);
    put_output(&w, &outs[3].name);
    w.transition(wu, 1200);

    let store = Store::default();
    let report = export(&w, &store, 10, 1300);
    assert_eq!((report.exported, report.files), (1, 2));
    assert!(report.failed.is_empty());
    assert_eq!(report.ack.acknowledged, [wu]);
    assert_eq!(w.wu(wu).assimilate_state, ASSIMILATE_DONE);

    // Only the present files, then the ledger last.
    let writes = store.writes.borrow().clone();
    assert_eq!(
        writes,
        [
            format!("files/{wu}-r1/{}", outs[0].name),
            format!("files/{wu}-r1/{}", outs[3].name),
            format!("ready/{wu}-r1.json")
        ]
    );
    let ledger = store.ledgers.borrow()[&format!("ready/{wu}-r1.json")].clone();
    assert_eq!(ledger["schema"], 2);
    assert_eq!(ledger["run"], "r1");
    assert_eq!(ledger["exported_at"], 1300);
    assert_eq!(ledger["files_prefix"], format!("files/{wu}-r1/"));
    assert_eq!(ledger["workunit"]["id"], wu);
    assert_eq!(ledger["workunit"]["app"], "a");
    let files = &ledger["workunit"]["canonical_result"]["files"];
    assert_eq!(files[0]["open_name"], "a");
    assert_eq!(files[1]["present"], false);

    // Nothing left: a second pass does nothing.
    let again = export(&w, &store, 10, 1400);
    assert_eq!(again.exported, 0);
    assert_eq!(store.writes.borrow().len(), 3);
}

#[test]
fn a_copy_that_does_not_match_the_listed_md5_leaves_the_workunit_ready() {
    let w = World::new("trivial");
    let wu = ready_job(&w, "e2");
    let store = Store::default();
    store.corrupt.set(true);
    let report = export(&w, &store, 10, 1300);
    assert_eq!(report.exported, 0);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, wu);
    assert!(report.failed[0].1.contains("MD5"), "{}", report.failed[0].1);
    assert!(store.ledgers.borrow().is_empty());
    assert_eq!(w.wu(wu).assimilate_state, ASSIMILATE_READY);

    // Once copies are good again, the same keys are written and it is acknowledged.
    store.corrupt.set(false);
    let report = export(&w, &store, 10, 1400);
    assert_eq!(report.ack.acknowledged, [wu]);
    assert!(store
        .ledgers
        .borrow()
        .contains_key(&format!("ready/{wu}-r1.json")));
}

#[test]
fn a_store_failure_or_a_missing_output_leaves_the_workunit_ready() {
    let w = World::new("trivial");
    let wu = ready_job(&w, "e3");
    let store = Store::default();
    store.fail.set(true);
    let report = export(&w, &store, 10, 1300);
    assert_eq!((report.exported, report.failed.len()), (0, 1));
    assert_eq!(w.wu(wu).assimilate_state, ASSIMILATE_READY);

    // The output listed as present is gone by the time of the copy.
    store.fail.set(false);
    let page = ready(&w, AssimilateList::Ready, 0, 0, 10);
    let name = page.workunits[0].canonical_result.as_ref().unwrap().files[0]
        .name
        .clone();
    let missing = Store::default();
    let report = block_on(cb_core::export::export_pass(
        &w.db,
        &w.files,
        &Vanishing {
            inner: Export {
                w: &w,
                store: &missing,
            },
        },
        Default::default(),
        10,
        1300,
        "r1",
    ))
    .unwrap();
    assert_eq!(report.failed.len(), 1);
    assert!(report.failed[0].1.contains(&name));
    assert!(missing.ledgers.borrow().is_empty());
    assert_eq!(w.wu(wu).assimilate_state, ASSIMILATE_READY);
}

/// A store whose source objects disappear between the list and the copy.
struct Vanishing<'a> {
    inner: Export<'a>,
}

#[async_trait(?Send)]
impl cb_core::export::ResultStore for Vanishing<'_> {
    async fn copy_output(
        &self,
        _name: &str,
        _key: &str,
        _md5: &str,
    ) -> CoreResult<Option<FileStat>> {
        Ok(None)
    }
    async fn put(&self, key: &str, bytes: Vec<u8>) -> CoreResult<()> {
        self.inner.put(key, bytes).await
    }
    async fn get(&self, key: &str) -> CoreResult<Option<Vec<u8>>> {
        self.inner.get(key).await
    }
}

#[test]
fn a_failed_workunit_gets_a_ledger_and_no_files() {
    let w = World::new("trivial");
    let wu = w.submit("e4", 1000, 1, 1);
    let mut now = 1100;
    while let Some(r) = w
        .results(wu)
        .into_iter()
        .find(|r| r.server_state == RESULT_SERVER_STATE_UNSENT)
    {
        w.dispatch(&r, 1, now);
        w.report(&r, now + 10, None, 1);
        w.transition(wu, now + 10);
        now += 100;
    }
    let store = Store::default();
    let report = export(&w, &store, 10, now);
    assert_eq!((report.exported, report.files), (1, 0));
    assert_eq!(report.ack.acknowledged, [wu]);
    assert_eq!(*store.writes.borrow(), [format!("ready/{wu}-r1.json")]);
    let ledger = store.ledgers.borrow()[&format!("ready/{wu}-r1.json")].clone();
    assert_eq!(
        ledger["workunit"]["error_mask"],
        WU_ERROR_TOO_MANY_ERROR_RESULTS
    );
    assert!(ledger["workunit"]["canonical_result"].is_null());
}

#[test]
fn export_takes_at_most_limit_workunits_oldest_first() {
    let w = World::new("trivial");
    let a = ready_job(&w, "e5");
    let b = ready_job(&w, "e6");
    let c = ready_job(&w, "e7");
    let store = Store::default();
    let first = export(&w, &store, 2, 1300);
    assert_eq!(first.ack.acknowledged, [a, b]);
    assert!(first.has_more);
    let second = export(&w, &store, 2, 1300);
    assert_eq!(second.ack.acknowledged, [c]);
    assert!(!second.has_more);
}

#[test]
fn a_reopened_workunit_is_published_again_under_another_run() {
    let w = World::new("trivial");
    let wu = ready_job(&w, "e8");
    let store = Store::default();
    export_run(&w, &store, Default::default(), 10, 1300, "a");
    let first = store.writes.borrow().clone();
    assert_eq!(
        block_on(reopen_assimilation(&w.db, &[wu], 1350)).unwrap(),
        [wu]
    );
    let report = export_run(&w, &store, Default::default(), 10, 1400, "b");
    assert_eq!(report.ack.acknowledged, [wu]);
    let second = store.writes.borrow()[first.len()..].to_vec();
    assert_eq!(second.len(), first.len());
    // Same layout, other run; the first publication is untouched.
    for (a, b) in first.iter().zip(&second) {
        assert_eq!(a.replace("-a", "-b"), *b);
        assert_ne!(a, b);
    }
    let ledgers = store.ledgers.borrow();
    assert_eq!(ledgers[&format!("ready/{wu}-a.json")]["exported_at"], 1300);
    assert_eq!(ledgers[&format!("ready/{wu}-b.json")]["exported_at"], 1400);
    assert_eq!(ledgers[&format!("ready/{wu}-b.json")]["run"], "b");
    assert_eq!(
        cb_core::export::file_key(wu, "b", "f"),
        format!("files/{wu}-b/f")
    );
}

/// A result template with a required output `a`, an optional one `b` and one
/// without an upload URL `c`.
const MIXED_FILES: &str = "<output_template>\n\
<file_info><name><OUTFILE_0/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<file_info><name><OUTFILE_1/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<file_info><name><OUTFILE_2/></name><generated_locally/></file_info>\n\
<result>\n\
<file_ref><file_name><OUTFILE_0/></file_name><open_name>a</open_name></file_ref>\n\
<file_ref><file_name><OUTFILE_1/></file_name><open_name>b</open_name><optional/></file_ref>\n\
<file_ref><file_name><OUTFILE_2/></file_name><open_name>c</open_name></file_ref>\n\
</result>\n</output_template>\n";

/// A quorum-1 job with `MIXED_FILES` whose outputs `present` are stored, ready
/// to assimilate. Returns the workunit and its output file names.
fn mixed_job(
    w: &World,
    name: &str,
    present: &[usize],
) -> (i64, Vec<cb_core::template::OutputFile>) {
    let wu = w.submit_job_with(
        JobSpec {
            name: name.into(),
            min_quorum: Some(1),
            target_nresults: Some(1),
            ..Default::default()
        },
        MIXED_FILES,
        1000,
    );
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("x"), 0);
    w.files.objects.borrow_mut().clear();
    let outs = cb_core::template::output_files(&rs[0].xml_doc_in);
    for i in present {
        put_output(w, &outs[*i].name);
    }
    w.transition(wu, 1200);
    assert_eq!(w.wu(wu).assimilate_state, ASSIMILATE_READY);
    (wu, outs)
}

#[test]
fn a_required_output_missing_at_listing_leaves_the_workunit_ready() {
    let w = World::new("trivial");
    let (wu, outs) = mixed_job(&w, "e9", &[0, 1]);
    assert!(outs[0].uploadable && outs[1].uploadable && !outs[2].uploadable);
    // The required output disappears from the project bucket after validation.
    w.files
        .objects
        .borrow_mut()
        .remove(&(FileKind::Upload, outs[0].name.clone()));
    let store = Store::default();
    let report = export(&w, &store, 10, 1300);
    assert_eq!(report.exported, 0);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, wu);
    assert!(
        report.failed[0].1.contains("required"),
        "{}",
        report.failed[0].1
    );
    assert!(report.ack.acknowledged.is_empty());
    assert_eq!(w.wu(wu).assimilate_state, ASSIMILATE_READY);
    // No ledger, so the optional file copied before it is never published.
    assert!(store.ledgers.borrow().is_empty());

    // Back in place: the next pass exports it.
    put_output(&w, &outs[0].name);
    let report = export(&w, &store, 10, 1400);
    assert_eq!((report.exported, report.files), (1, 2));
    assert_eq!(report.ack.acknowledged, [wu]);
}

#[test]
fn a_missing_optional_or_non_uploadable_output_is_still_exported() {
    let w = World::new("trivial");
    let (wu, outs) = mixed_job(&w, "e10", &[0]);
    let store = Store::default();
    let report = export(&w, &store, 10, 1300);
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!((report.exported, report.files), (1, 1));
    assert_eq!(report.ack.acknowledged, [wu]);
    assert_eq!(
        *store.writes.borrow(),
        [
            format!("files/{wu}-r1/{}", outs[0].name),
            format!("ready/{wu}-r1.json")
        ]
    );
    let ledger = store.ledgers.borrow()[&format!("ready/{wu}-r1.json")].clone();
    let files = &ledger["workunit"]["canonical_result"]["files"];
    assert_eq!(files[0]["present"], true);
    assert_eq!(files[1]["present"], false);
    assert_eq!(files[2]["present"], false);
}

#[test]
fn failing_workunits_do_not_block_newer_ones() {
    let w = World::new("trivial");
    let a = ready_job(&w, "e11");
    let b = ready_job(&w, "e12");
    let c = ready_job(&w, "e13");
    // The two oldest lose their outputs, so they fail on every pass.
    let page = ready(&w, AssimilateList::Ready, 0, 0, 10);
    for wu in &page.workunits[..2] {
        for f in &wu.canonical_result.as_ref().unwrap().files {
            w.files
                .objects
                .borrow_mut()
                .remove(&(FileKind::Upload, f.name.clone()));
        }
    }
    let store = Store::default();
    let first = export_run(&w, &store, Default::default(), 2, 1300, "r1");
    assert_eq!(first.exported, 0);
    assert_eq!(first.failed.iter().map(|f| f.0).collect::<Vec<_>>(), [a, b]);
    assert!(first.has_more);
    assert_eq!(first.next.after, b);
    assert!(first.next.until >= c);

    // Walking on from the cursor reaches the newer workunit.
    let second = export_run(&w, &store, first.next, 2, 1300, "r1");
    assert_eq!(second.ack.acknowledged, [c]);
    assert!(!second.has_more);
    assert_eq!(second.next, cb_core::export::Cursor::default());
    assert_eq!(w.wu(a).assimilate_state, ASSIMILATE_READY);
    assert_eq!(w.wu(b).assimilate_state, ASSIMILATE_READY);

    // At the end the walk starts over from the oldest.
    let third = export_run(&w, &store, second.next, 2, 1400, "r1");
    assert_eq!(third.failed.len(), 2);
}

#[test]
fn the_cursor_round_trips_and_a_bad_one_reads_as_the_start() {
    use cb_core::export::{read_cursor, write_cursor, Cursor, CURSOR_KEY};
    let w = World::new("trivial");
    let store = Store::default();
    let ex = Export {
        w: &w,
        store: &store,
    };
    assert_eq!(block_on(read_cursor(&ex)).unwrap(), Cursor::default());
    block_on(write_cursor(
        &ex,
        Cursor {
            after: 42,
            until: 99,
        },
    ))
    .unwrap();
    assert_eq!(store.writes.borrow().last().unwrap(), CURSOR_KEY);
    assert_eq!(
        block_on(read_cursor(&ex)).unwrap(),
        Cursor {
            after: 42,
            until: 99
        }
    );

    // A cursor written before `until` existed reads with until 0.
    store
        .blobs
        .borrow_mut()
        .insert(CURSOR_KEY.to_string(), br#"{"after":5}"#.to_vec());
    assert_eq!(
        block_on(read_cursor(&ex)).unwrap(),
        Cursor { after: 5, until: 0 }
    );

    for garbage in [&b"not json"[..], b"{}", b"{\"after\":\"x\"}", b""] {
        store
            .blobs
            .borrow_mut()
            .insert(CURSOR_KEY.to_string(), garbage.to_vec());
        assert_eq!(
            block_on(read_cursor(&ex)).unwrap(),
            Cursor::default(),
            "{garbage:?}"
        );
    }
}

#[test]
fn the_walk_ends_at_the_id_bound_it_started_with() {
    use cb_core::export::Cursor;
    let w = World::new("trivial");
    let a = ready_job(&w, "w1");
    let b = ready_job(&w, "w2");
    let store = Store::default();
    // Make the first two fail so they stay ready and the walk is visible.
    let page = ready(&w, AssimilateList::Ready, 0, 0, 10);
    for wu in &page.workunits {
        for f in &wu.canonical_result.as_ref().unwrap().files {
            w.files
                .objects
                .borrow_mut()
                .remove(&(FileKind::Upload, f.name.clone()));
        }
    }
    let first = export_run(&w, &store, Cursor::default(), 1, 1300, "r1");
    assert_eq!(first.failed.iter().map(|f| f.0).collect::<Vec<_>>(), [a]);
    assert_eq!(first.next, Cursor { after: a, until: b });

    // Newer workunits become ready while the walk is under way.
    let c = ready_job(&w, "w3");
    let d = ready_job(&w, "w4");
    assert!(c > b && d > c);
    let second = export_run(&w, &store, first.next, 1, 1300, "r1");
    assert_eq!(second.failed.iter().map(|f| f.0).collect::<Vec<_>>(), [b]);
    assert!(!second.has_more);
    assert_eq!(second.next, Cursor::default());
    assert!(second.ack.acknowledged.is_empty());
    assert_eq!(w.wu(c).assimilate_state, ASSIMILATE_READY);
    assert_eq!(w.wu(d).assimilate_state, ASSIMILATE_READY);

    // The next walk starts over and picks them up.
    let third = export_run(&w, &store, second.next, 10, 1400, "r1");
    assert_eq!(third.ack.acknowledged, [c, d]);
    assert_eq!(third.failed.iter().map(|f| f.0).collect::<Vec<_>>(), [a, b]);
}

#[test]
fn a_storage_error_fails_only_its_workunit() {
    let w = World::new("trivial");
    let a = ready_job(&w, "s1");
    let b = ready_job(&w, "s2");
    let c = ready_job(&w, "s3");
    let page = ready(&w, AssimilateList::Ready, 0, 0, 10);
    let bad = page.workunits[1].canonical_result.as_ref().unwrap().files[0]
        .name
        .clone();
    assert_eq!(page.workunits[1].id, b);
    w.files.fail_stat.borrow_mut().push(bad);
    let store = Store::default();
    let report = export(&w, &store, 10, 1300);
    assert_eq!(report.exported, 2);
    assert_eq!(report.ack.acknowledged, [a, c]);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, b);
    assert!(
        report.failed[0].1.starts_with("storage:"),
        "{}",
        report.failed[0].1
    );
    assert_eq!(w.wu(b).assimilate_state, ASSIMILATE_READY);
    assert_eq!(w.wu(a).assimilate_state, ASSIMILATE_DONE);
    assert_eq!(w.wu(c).assimilate_state, ASSIMILATE_DONE);
    assert!(!store
        .ledgers
        .borrow()
        .contains_key(&format!("ready/{b}-r1.json")));
}

#[test]
fn an_output_named_twice_is_copied_once() {
    const TWICE: &str = "<output_template>\n\
<file_info><name><OUTFILE_0/></name><max_nbytes>100</max_nbytes><url><UPLOAD_URL/></url></file_info>\n\
<result>\n\
<file_ref><file_name><OUTFILE_0/></file_name><open_name>one</open_name></file_ref>\n\
<file_ref><file_name><OUTFILE_0/></file_name><open_name>two</open_name></file_ref>\n\
</result>\n</output_template>\n";
    let w = World::new("trivial");
    let wu = w.submit_job_with(
        JobSpec {
            name: "t1".into(),
            min_quorum: Some(1),
            target_nresults: Some(1),
            ..Default::default()
        },
        TWICE,
        1000,
    );
    let rs = w.results(wu);
    w.dispatch(&rs[0], 1, 1100);
    w.report(&rs[0], 1200, Some("x"), 0);
    w.files.objects.borrow_mut().clear();
    let outs = cb_core::template::output_files(&rs[0].xml_doc_in);
    put_output(&w, &outs[0].name);
    w.transition(wu, 1200);
    assert_eq!(w.wu(wu).assimilate_state, ASSIMILATE_READY);

    let store = Store::default();
    let report = export(&w, &store, 10, 1300);
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!((report.exported, report.files), (1, 1));
    assert_eq!(report.ack.acknowledged, [wu]);
    assert_eq!(
        *store.writes.borrow(),
        [
            format!("files/{wu}-r1/{}", outs[0].name),
            format!("ready/{wu}-r1.json")
        ]
    );
    let ledger = store.ledgers.borrow()[&format!("ready/{wu}-r1.json")].clone();
    let files = ledger["workunit"]["canonical_result"]["files"]
        .as_array()
        .unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["name"], files[1]["name"]);
    assert_eq!(files[0]["open_name"], "one");
    assert_eq!(files[1]["open_name"], "two");
}
