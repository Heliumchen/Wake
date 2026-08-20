//! Store 写入/搜索/删除语义的往返测试(临时库,不碰真实索引)。
//! 覆盖 CLAUDE.md 不变量 3:tombstone 防复活、user_data 独立表重建不丢。

use wake_core::db::Store;
use wake_core::models::*;

fn temp_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("test.db")).expect("open store");
    (dir, store)
}

fn meta(key: &str, title: &str) -> SessionMeta {
    SessionMeta {
        key: key.to_string(),
        id: key.split(':').nth(1).unwrap_or(key).to_string(),
        agent: AgentId::ClaudeCode,
        title: title.to_string(),
        project_path: "/tmp/proj".into(),
        project_name: "proj".into(),
        file_path: format!("/tmp/fixtures/{key}.jsonl"),
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_100_000,
        message_count: 2,
        size_bytes: 128,
        git_branch: None,
        model: None,
        tokens_used: None,
        archived: false,
        source: None,
        favorite: false,
        pinned: false,
    }
}

fn unit(seq: i64, role: Role, text: &str) -> IndexUnit {
    IndexUnit {
        seq,
        sidechain_id: None,
        role,
        timestamp: Some(1_700_000_000_000 + seq),
        text: text.to_string(),
    }
}

#[test]
fn search_roundtrip_hits_correct_seq() {
    let (_dir, store) = temp_store();
    let m = meta("claude-code:s1", "测试会话");
    let units = vec![
        unit(0, Role::User, "请帮我实现二维码扫描"),
        unit(3, Role::Assistant, "好的,用 useEffect( 挂载扫描器"),
    ];
    store.write_session(&m, m.updated_at, &units).unwrap();

    // 中文 trigram
    let (hits, degraded) = store.search("二维码", &[], None, 10).unwrap();
    assert!(!degraded, "3 码点应走 FTS 不降级");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session.key, "claude-code:s1");
    assert_eq!(hits[0].seq, 0, "命中 seq 必须等于写入时的消息 seq");

    // 代码子串
    let (hits, _) = store.search("useEffect(", &[], None, 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].seq, 3);

    // <3 码点降级 LIKE
    let (hits, degraded) = store.search("好的", &[], None, 10).unwrap();
    assert!(degraded, "2 码点应降级");
    assert_eq!(hits.len(), 1);
}

#[test]
fn tombstone_primitives() {
    let (_dir, store) = temp_store();
    let m = meta("codex:s2", "会被删除的会话");
    store.write_session(&m, m.updated_at, &[]).unwrap();
    assert!(store.get_session("codex:s2").unwrap().is_some());

    // remove_session(tombstone=true) 后按 file_path 记墓碑。
    // 注意分层:write_meta_only 是纯写入原语、不查墓碑——防复活由
    // scanner 两条路径先过 is_tombstoned 保证(端到端见 scanner_finale.rs)
    store.remove_session("codex:s2", true).unwrap();
    assert!(store.get_session("codex:s2").unwrap().is_none());
    assert!(store.is_tombstoned(&m.file_path));
    assert!(!store.is_tombstoned("/tmp/other.jsonl"));
}

#[test]
fn user_data_survives_rebuild() {
    let (_dir, store) = temp_store();
    let m = meta("claude-code:s3", "收藏的会话");
    store.write_session(&m, m.updated_at, &[]).unwrap();
    store.set_user_data("claude-code:s3", Some(true), Some(true)).unwrap();

    // 重建索引(sessions/messages 清空重来)后,收藏/置顶必须还在
    store.rebuild_all().unwrap();
    store.write_session(&m, m.updated_at, &[]).unwrap();
    let got = store.get_session("claude-code:s3").unwrap().unwrap();
    assert!(got.favorite, "重建后收藏丢失 = user_data 未独立");
    assert!(got.pinned, "重建后置顶丢失 = user_data 未独立");
}

#[test]
fn list_sessions_filters_and_counts() {
    let (_dir, store) = temp_store();
    let mut a = meta("claude-code:s4", "A 会话");
    let mut b = meta("codex:s5", "B 会话");
    b.agent = AgentId::Codex;
    a.updated_at = 2_000;
    b.updated_at = 1_000;
    store.write_session(&a, a.updated_at, &[]).unwrap();
    store.write_session(&b, b.updated_at, &[]).unwrap();

    let all = SessionFilter {
        agents: vec![],
        project_path: None,
        favorite_only: false,
        include_archived: false,
        title_query: None,
        sort: SortKey::Updated,
        ascending: false,
        limit: 10,
        offset: 0,
    };
    let (sessions, total) = store.list_sessions(&all).unwrap();
    assert_eq!(total, 2);
    assert_eq!(sessions[0].key, "claude-code:s4", "默认按 updated 降序");

    let only_codex = SessionFilter { agents: vec![AgentId::Codex], ..all };
    let (sessions, total) = store.list_sessions(&only_codex).unwrap();
    assert_eq!(total, 1);
    assert_eq!(sessions[0].key, "codex:s5");
}

#[test]
fn custom_title_overrides_parsed_and_survives_rebuild() {
    let (_dir, store) = temp_store();
    let m = meta("claude-code:s6", "解析出来的标题");
    store.write_session(&m, m.updated_at, &[]).unwrap();
    assert_eq!(store.get_session("claude-code:s6").unwrap().unwrap().title, "解析出来的标题");
    assert_eq!(store.custom_title("claude-code:s6").unwrap(), None);

    store.set_custom_title("claude-code:s6", Some("我自己起的名字")).unwrap();
    let got = store.get_session("claude-code:s6").unwrap().unwrap();
    assert_eq!(got.title, "我自己起的名字", "改名应压过解析标题");
    assert_eq!(store.custom_title("claude-code:s6").unwrap().as_deref(), Some("我自己起的名字"));

    // 重扫会刷新 sessions.title,但覆盖层在 user_data,不该被冲掉
    let mut rescanned = m.clone();
    rescanned.title = "重扫后变了的解析标题".into();
    store.write_session(&rescanned, rescanned.updated_at, &[]).unwrap();
    assert_eq!(
        store.get_session("claude-code:s6").unwrap().unwrap().title,
        "我自己起的名字",
        "重扫覆盖了改名 = COALESCE 没生效"
    );

    // 索引整体重建同样不丢(与收藏/置顶同一张表)
    store.rebuild_all().unwrap();
    store.write_session(&rescanned, rescanned.updated_at, &[]).unwrap();
    assert_eq!(store.get_session("claude-code:s6").unwrap().unwrap().title, "我自己起的名字");

    // 清空 = 回落解析标题,不是显示空白
    store.set_custom_title("claude-code:s6", None).unwrap();
    assert_eq!(
        store.get_session("claude-code:s6").unwrap().unwrap().title,
        "重扫后变了的解析标题"
    );
    assert_eq!(store.custom_title("claude-code:s6").unwrap(), None);

    // 纯空白同样按清除处理
    store.set_custom_title("claude-code:s6", Some("  ")).unwrap();
    assert_eq!(store.custom_title("claude-code:s6").unwrap(), None);
}

#[test]
fn custom_title_is_searchable_and_keeps_favorite() {
    let (_dir, store) = temp_store();
    let m = meta("claude-code:s7", "Untitled ramble");
    store.write_session(&m, m.updated_at, &[]).unwrap();
    store.set_user_data("claude-code:s7", Some(true), None).unwrap();
    store.set_custom_title("claude-code:s7", Some("腾讯云成本预测")).unwrap();

    let f = |q: Option<&str>| SessionFilter {
        agents: vec![],
        project_path: None,
        favorite_only: false,
        include_archived: false,
        title_query: q.map(str::to_string),
        sort: SortKey::Updated,
        ascending: false,
        limit: 50,
        offset: 0,
    };
    // 改完名要能用新名字搜到——否则用户找不回自己刚命名的会话
    let (hits, _) = store.list_sessions(&f(Some("成本预测"))).unwrap();
    assert_eq!(hits.len(), 1, "侧栏按标题过滤没吃到 custom_title");
    assert_eq!(hits[0].title, "腾讯云成本预测");
    assert!(hits[0].favorite, "改名不该动收藏位");

    // 原标题已被覆盖,不该再命中
    let (old, _) = store.list_sessions(&f(Some("ramble"))).unwrap();
    assert!(old.is_empty(), "覆盖后仍能用旧标题搜到 = 过滤条件没统一");
}

/// DDL 是一串 `CREATE TABLE IF NOT EXISTS`,对已存在的库是空操作——老用户升级
/// 后加列全靠 open 时的 ALTER。这里手搓一个 v0.2.1 形制的旧库来守这条路径:
/// 漏了迁移的话,新建库测起来一切正常,升级上来的库改名永远存不住。
#[test]
fn opening_a_pre_rename_db_migrates_and_keeps_user_data() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("legacy.db");
    {
        let conn = rusqlite::Connection::open(&path).expect("create legacy db");
        conn.execute_batch(
            "CREATE TABLE user_data (
               session_key TEXT PRIMARY KEY,
               favorite    INTEGER DEFAULT 0,
               pinned      INTEGER DEFAULT 0,
               updated_at  INTEGER
             );
             INSERT INTO user_data VALUES ('claude-code:s8', 1, 1, 123);",
        )
        .expect("seed legacy user_data");
    }

    let store = Store::open(&path).expect("open legacy db");
    let m = meta("claude-code:s8", "旧库里的会话");
    store.write_session(&m, m.updated_at, &[]).unwrap();

    let got = store.get_session("claude-code:s8").unwrap().unwrap();
    assert!(got.favorite && got.pinned, "迁移把老的收藏/置顶弄丢了");

    store.set_custom_title("claude-code:s8", Some("升级后改的名")).unwrap();
    assert_eq!(
        store.get_session("claude-code:s8").unwrap().unwrap().title,
        "升级后改的名",
        "ALTER 没跑成 = 老库改名存不住"
    );

    // 重复开库不能因二次 ALTER 报错(每次 open 都会走 migrate)
    drop(store);
    let store = Store::open(&path).expect("reopen migrated db");
    assert_eq!(
        store.custom_title("claude-code:s8").unwrap().as_deref(),
        Some("升级后改的名")
    );
}

/// 同一个会话文件换了 key(adapter 改了 key 形制,或会话被重新归属到另一家
/// agent)。`sessions.file_path` 是 UNIQUE 而 upsert 只认 key 冲突——不清旧行
/// 的话整个扫描事务会以 UNIQUE constraint 失败,那一轮新数据一条都进不来。
#[test]
fn rekeying_the_same_file_replaces_the_old_row_and_carries_user_data() {
    let (_dir, store) = temp_store();
    let mut old = meta("grok-build:abc", "Grok 会话");
    old.file_path = "/Users/t/.grok/sessions/enc/abc/updates.jsonl".into();
    store
        .write_session(&old, old.updated_at, &[unit(0, Role::User, "二维码扫描组件")])
        .unwrap();
    store.set_user_data("grok-build:abc", Some(true), Some(true)).unwrap();
    store.set_custom_title("grok-build:abc", Some("我改的名字")).unwrap();

    // 同一个文件,新 adapter 给出的新 key
    let mut new = old.clone();
    new.key = "grok:abc".into();
    new.agent = AgentId::Codex; // 归属换家也是同一条路径
    store
        .write_session(&new, new.updated_at, &[unit(0, Role::User, "二维码扫描组件")])
        .expect("换 key 写入不该因 UNIQUE(file_path) 失败");

    assert!(store.get_session("grok-build:abc").unwrap().is_none(), "旧行没被腾掉");
    let got = store.get_session("grok:abc").unwrap().unwrap();
    assert!(got.favorite && got.pinned, "换 key 把收藏/置顶弄丢了");
    assert_eq!(got.title, "我改的名字", "换 key 把改名弄丢了");

    // 旧 key 的消息与 FTS 行一并清掉,搜索不该返回两条
    let (hits, _) = store.search("二维码", &[], None, 10).unwrap();
    assert_eq!(hits.len(), 1, "旧 key 的 FTS 行残留 = 搜索出重复/悬空结果");
    assert_eq!(hits[0].session.key, "grok:abc");

    // known_files 报的是新归属,增量扫描才不会把它当成没变过
    let known = store.known_files().unwrap();
    let k = known.get(&new.file_path).expect("known_files 少了这个文件");
    assert_eq!(k.key, "grok:abc");
    assert_eq!(k.agent, "codex");
}
