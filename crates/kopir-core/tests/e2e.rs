//! Настоящие узлы на loopback: настоящий QUIC, настоящие файлы.

use kopir_core::proto::OfferItem;
use kopir_core::transfer::{self, LocalItem};
use kopir_core::*;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedReceiver;

struct T {
    node: Node,
    rx: UnboundedReceiver<Event>,
    dir: TempDir,
    addr: String,
}

fn free_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn cfg(dir: &Path, port: u16) -> NodeConfig {
    let mut c = NodeConfig::new(dir.join("data"), dir.join("in"));
    c.quic_port = port;
    c.guest_port = 0;
    c.discovery = false;
    c
}

async fn node(name: &str) -> T {
    let dir = TempDir::new().unwrap();
    let port = free_port();
    let (node, rx) = Node::start(cfg(dir.path(), port)).await.unwrap();
    let mut s = node.snapshot().settings;
    s.name = name.into();
    node.update_settings(s).unwrap();
    T { node, rx, dir, addr: format!("127.0.0.1:{port}") }
}

impl T {
    async fn wait<R>(&mut self, mut f: impl FnMut(&Event) -> Option<R>) -> R {
        tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                let e = self.rx.recv().await.expect("узел остановился");
                if let Some(r) = f(&e) {
                    return r;
                }
            }
        })
        .await
        .expect("событие не пришло")
    }

    async fn done(&mut self, id: Option<&str>) -> TransferInfo {
        self.wait(|e| match e {
            Event::Transfer { transfer } if transfer.state.finished() && id.is_none_or(|i| i == transfer.id) => Some(transfer.clone()),
            _ => None,
        })
        .await
    }

    fn peer(&self, id: &str) -> Option<PeerView> {
        self.node.snapshot().peers.into_iter().find(|p| p.id == id)
    }

    fn inbox(&self) -> PathBuf {
        self.dir.path().join("in")
    }

    fn src(&self) -> PathBuf {
        let p = self.dir.path().join("src");
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

/// `a` просит сопряжения у `b`, код берётся с экрана `b`.
async fn pair(a: &mut T, b: &mut T) {
    let req = a.node.pair(&b.addr).unwrap();
    let code = b.wait(|e| if let Event::PairShowCode { code, .. } = e { Some(code.clone()) } else { None }).await;
    a.wait(|e| matches!(e, Event::PairEnterCode { .. }).then_some(())).await;
    a.node.submit_code(&req, Some(code));
    let ok = a.wait(|e| if let Event::PairDone { ok, .. } = e { Some(*ok) } else { None }).await;
    assert!(ok);
    b.wait(|e| matches!(e, Event::PairDone { ok: true, .. }).then_some(())).await;
    for _ in 0..50 {
        if a.peer(&b.node.id()).is_some_and(|p| p.connected) && b.peer(&a.node.id()).is_some_and(|p| p.connected) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("сессия не поднялась");
}

async fn guest(a: &mut T, b: &mut T) {
    a.node.guest_connect(&b.addr).unwrap();
    let (req, sas_b) = b.wait(|e| if let Event::GuestRequest { req, sas, .. } = e { Some((req.clone(), sas.clone())) } else { None }).await;
    let sas_a = a.wait(|e| if let Event::GuestWaiting { sas, .. } = e { Some(sas.clone()) } else { None }).await;
    assert_eq!(sas_a, sas_b, "код сверки совпадает на обеих сторонах");
    b.node.resolve_guest(&req, true);
    a.wait(|e| matches!(e, Event::GuestDone { ok: true, .. }).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

fn write_tree(root: &Path) -> HashMap<String, Vec<u8>> {
    let mut m = HashMap::new();
    let mut put = |rel: &str, data: Vec<u8>| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, &data).unwrap();
        m.insert(rel.to_string(), data);
    };
    put("папка/большой.bin", (0..30_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect());
    put("папка/пустой.txt", vec![]);
    for i in 0..300 {
        put(&format!("папка/мелочь/{i}.txt"), format!("файл {i}").into_bytes());
    }
    std::fs::create_dir_all(root.join("папка/пустая папка")).unwrap();
    m
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_with_code_persists_and_reconnects() {
    let mut a = node("Ноутбук").await;
    let mut b = node("Игровой").await;
    pair(&mut a, &mut b).await;
    let bid = b.node.id();
    let aid = a.node.id();
    assert_eq!(a.peer(&bid).unwrap().kind, PeerKind::Trusted);
    assert_eq!(a.peer(&bid).unwrap().name, "Игровой");
    assert_eq!(b.peer(&aid).unwrap().name, "Ноутбук");

    // Перезапуск: то же хранилище, тот же порт. Код больше не спрашивается.
    let port: u16 = b.addr.rsplit(':').next().unwrap().parse().unwrap();
    b.node.shutdown();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (node2, rx2) = Node::start(cfg(b.dir.path(), port)).await.unwrap();
    assert_eq!(node2.id(), bid, "личность устройства сохранилась");
    b.node = node2;
    b.rx = rx2;
    let mut up = false;
    for _ in 0..200 {
        if b.peer(&aid).is_some_and(|p| p.connected) && a.peer(&bid).is_some_and(|p| p.connected) {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(up, "доверенные устройства сами соединились после перезапуска");
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_code_then_right_code() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    let req = a.node.pair(&b.addr).unwrap();
    let code = b.wait(|e| if let Event::PairShowCode { code, .. } = e { Some(code.clone()) } else { None }).await;
    a.wait(|e| matches!(e, Event::PairEnterCode { wrong: false, .. }).then_some(())).await;
    let bad = if code == "000000" { "000001" } else { "000000" };
    a.node.submit_code(&req, Some(bad.into()));
    let left = a.wait(|e| if let Event::PairEnterCode { wrong: true, attempts_left, .. } = e { Some(*attempts_left) } else { None }).await;
    assert_eq!(left, 2);
    a.node.submit_code(&req, Some(code));
    assert!(a.wait(|e| if let Event::PairDone { ok, .. } = e { Some(*ok) } else { None }).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn three_wrong_codes_burn_the_attempt() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    let req = a.node.pair(&b.addr).unwrap();
    let code = b.wait(|e| if let Event::PairShowCode { code, .. } = e { Some(code.clone()) } else { None }).await;
    let bad = if code == "111111" { "222222" } else { "111111" };
    for _ in 0..3 {
        a.wait(|e| matches!(e, Event::PairEnterCode { .. }).then_some(())).await;
        a.node.submit_code(&req, Some(bad.into()));
    }
    assert!(!a.wait(|e| if let Event::PairDone { ok, .. } = e { Some(*ok) } else { None }).await);
    assert!(!b.wait(|e| if let Event::PairDone { ok, .. } = e { Some(*ok) } else { None }).await);
    assert!(a.peer(&b.node.id()).is_none());
    assert!(b.peer(&a.node.id()).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn stranger_cannot_claim_to_be_trusted() {
    let a = node("A").await;
    let b = node("B").await;
    let e = b.node.raw_dial_trusted(a.addr.parse().unwrap()).await.unwrap_err();
    assert!(e.to_string().contains("не сопряжено"), "{e}");
    assert!(a.peer(&b.node.id()).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn folder_transfer_is_exact_and_names_do_not_collide() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let want = write_tree(&a.src());
    let peer = b.node.id();

    let id = a.node.send_files(&peer, vec![a.src().join("папка")]).await.unwrap();
    let t = a.done(Some(&id)).await;
    assert_eq!(t.state, TransferState::Done, "{:?}", t.error);
    let r = b.done(None).await;
    assert_eq!(r.state, TransferState::Done);
    assert_eq!(r.saved_to.as_deref(), Some(b.inbox().join("папка").as_path()));
    for (rel, data) in &want {
        assert_eq!(&std::fs::read(b.inbox().join(rel)).unwrap(), data, "{rel}");
    }
    assert!(b.inbox().join("папка/пустая папка").is_dir());

    // Вторая отправка той же папки ничего не перезаписывает.
    let id2 = a.node.send_files(&peer, vec![a.src().join("папка/пустой.txt")]).await.unwrap();
    a.done(Some(&id2)).await;
    let id3 = a.node.send_files(&peer, vec![a.src().join("папка/пустой.txt")]).await.unwrap();
    a.done(Some(&id3)).await;
    assert!(b.inbox().join("пустой.txt").is_file());
    assert!(b.inbox().join("пустой (1).txt").is_file());
    assert!(!walk(&b.inbox()).iter().any(|p| p.to_string_lossy().ends_with(".kopirpart")));
}

impl T {
    /// Как `wait`, но с явным сроком: докачка гигабайта в отладочной сборке не укладывается в 25 с.
    async fn wait_for<R>(&mut self, secs: u64, mut f: impl FnMut(&Event) -> Option<R>) -> R {
        tokio::time::timeout(Duration::from_secs(secs), async {
            loop {
                let e = self.rx.recv().await.expect("узел остановился");
                if let Some(r) = f(&e) {
                    return r;
                }
            }
        })
        .await
        .expect("событие не пришло")
    }

    async fn state(&mut self, id: &str, want: TransferState, secs: u64) -> TransferInfo {
        self.wait_for(secs, |e| match e {
            Event::Transfer { transfer } if transfer.id == id && transfer.state == want => Some(transfer.clone()),
            _ => None,
        })
        .await
    }
}

fn parts(p: &Path) -> Vec<PathBuf> {
    walk(p).into_iter().filter(|p| p.to_string_lossy().ends_with(".kopirpart")).collect()
}

/// Пачка: мелкий файл и большой. Обрыв посреди большого.
async fn start_and_cut(a: &mut T, b: &mut T, batch: bool) -> (String, String, u64) {
    let dir = a.src().join("пачка");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("а.txt"), "первый").unwrap();
    std::fs::File::create(dir.join("фильм.bin")).unwrap().set_len(1_200_000_000).unwrap();
    let id = a.node.send_files_with(&b.node.id(), vec![dir], batch).await.unwrap();
    let rid = b
        .wait_for(60, |e| match e {
            Event::Transfer { transfer } if transfer.dir == Direction::In && transfer.state == TransferState::Active && transfer.done > 250_000_000 => Some(transfer.id.clone()),
            _ => None,
        })
        .await;
    b.node.disconnect(&a.node.id());
    a.state(&id, TransferState::Paused, 30).await;
    let pb = b.state(&rid, TransferState::Paused, 30).await;
    (id, rid, pb.done)
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupted_transfer_resumes_by_itself() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let (id, rid, got) = start_and_cut(&mut a, &mut b, true).await;
    assert_eq!(parts(&b.inbox()).len(), 1, "недокачанный файл остался: {:?}", walk(&b.inbox()));

    // Устройства переподключаются сами, передача идёт с того же места, а не с нуля.
    let first = b
        .wait_for(60, |e| match e {
            Event::Transfer { transfer } if transfer.id == rid && transfer.state == TransferState::Active && transfer.done > 1000 => Some(transfer.done),
            _ => None,
        })
        .await;
    assert!(first >= got * 9 / 10, "продолжилось с {first}, а было получено {got}");
    assert_eq!(a.state(&id, TransferState::Done, 120).await.state, TransferState::Done);
    let r = b.state(&rid, TransferState::Done, 120).await;
    assert!(r.error.is_none());

    // Всё в той же папке пачки, без дублей «(1)» и хвостов.
    let dirs = batch_dirs(&b.inbox());
    assert_eq!(dirs.len(), 1, "{:?}", walk(&b.inbox()));
    let pack = dirs[0].join("пачка");
    assert_eq!(std::fs::read(pack.join("а.txt")).unwrap(), "первый".as_bytes());
    assert_eq!(std::fs::metadata(pack.join("фильм.bin")).unwrap().len(), 1_200_000_000);
    assert_eq!(walk(&b.inbox()).len(), 4, "{:?}", walk(&b.inbox()));
    assert!(parts(&b.inbox()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_survives_receiver_restart() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let dir = a.src().join("пачка");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::File::create(dir.join("фильм.bin")).unwrap().set_len(1_200_000_000).unwrap();
    let id = a.node.send_files(&b.node.id(), vec![dir]).await.unwrap();
    let rid = b
        .wait_for(60, |e| match e {
            Event::Transfer { transfer } if transfer.dir == Direction::In && transfer.state == TransferState::Active && transfer.done > 250_000_000 => Some(transfer.id.clone()),
            _ => None,
        })
        .await;
    // Получателя закрыли посреди передачи и открыли снова.
    b.node.shutdown();
    a.state(&id, TransferState::Paused, 30).await;
    let T { node, rx, dir: bdir, addr } = b;
    drop(rx);
    drop(node);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let port: u16 = addr.rsplit(':').next().unwrap().parse().unwrap();
    let (node, rx) = Node::start(cfg(bdir.path(), port)).await.unwrap();
    assert_eq!(node.port(), port, "порт освободился");
    let mut b = T { node, rx, dir: bdir, addr };
    let shown = b.node.timeline(&a.node.id()).into_iter().find_map(|i| match i.body {
        TimelineBody::Files { transfer } if transfer.id == rid => Some(transfer.state),
        _ => None,
    });
    assert_eq!(shown, Some(TransferState::Paused), "после перезапуска передача ждёт продолжения");
    assert_eq!(a.state(&id, TransferState::Done, 120).await.state, TransferState::Done);
    assert_eq!(b.state(&rid, TransferState::Done, 120).await.state, TransferState::Done);
    assert_eq!(std::fs::metadata(b.inbox().join("пачка/фильм.bin")).unwrap().len(), 1_200_000_000);
    assert!(parts(&b.inbox()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn receiver_cancels_paused_transfer() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let (id, rid, _) = start_and_cut(&mut a, &mut b, false).await;
    b.node.cancel_transfer(&rid);
    assert_eq!(b.state(&rid, TransferState::Canceled, 10).await.state, TransferState::Canceled);
    assert!(parts(&b.inbox()).is_empty(), "{:?}", walk(&b.inbox()));
    // Отправитель узнаёт об отмене, когда снова на связи, и не начинает заново.
    assert_eq!(a.state(&id, TransferState::Canceled, 60).await.state, TransferState::Canceled);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(parts(&b.inbox()).is_empty());
    assert!(!b.inbox().join("пачка").join("фильм.bin").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn sender_cancels_paused_transfer() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let (id, rid, _) = start_and_cut(&mut a, &mut b, true).await;
    a.node.cancel_transfer(&id);
    assert_eq!(a.state(&id, TransferState::Canceled, 10).await.state, TransferState::Canceled);
    // Получатель удаляет недокачанное, как только узнаёт.
    assert_eq!(b.state(&rid, TransferState::Canceled, 60).await.state, TransferState::Canceled);
    assert!(parts(&b.inbox()).is_empty(), "{:?}", walk(&b.inbox()));
    assert!(!walk(&b.inbox()).iter().any(|p| p.ends_with("фильм.bin")));
}

#[tokio::test(flavor = "multi_thread")]
async fn week_old_paused_transfers_are_cleaned_up() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let (id, rid, _) = start_and_cut(&mut a, &mut b, true).await;
    a.node.cleanup_resume_older_than(Duration::ZERO);
    b.node.cleanup_resume_older_than(Duration::ZERO);
    let ta = a.state(&id, TransferState::Failed, 10).await;
    assert!(ta.error.unwrap().contains("неделю"));
    b.state(&rid, TransferState::Failed, 10).await;
    assert!(parts(&b.inbox()).is_empty());
    assert!(batch_dirs(&b.inbox()).iter().all(|d| !walk(d).iter().any(|p| p.ends_with("фильм.bin"))));
    // И ничего не продолжается после переподключения.
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(parts(&b.inbox()).is_empty(), "{:?}", walk(&b.inbox()));
}

/// Папки с датой и временем прямо в папке загрузок.
fn batch_dirs(inbox: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(inbox)
        .map(|d| d.flatten().map(|e| e.path()).filter(|p| p.is_dir() && p.file_name().unwrap().to_string_lossy().starts_with("20")).collect())
        .unwrap_or_default();
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn batch_mode_puts_each_send_into_its_own_dated_folder() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let peer = b.node.id();
    for n in ["один.txt", "два.txt"] {
        std::fs::write(a.src().join(n), n).unwrap();
    }
    let both = vec![a.src().join("один.txt"), a.src().join("два.txt")];

    let id = a.node.send_files_with(&peer, both.clone(), true).await.unwrap();
    assert_eq!(a.done(Some(&id)).await.state, TransferState::Done);
    let r1 = b.done(None).await;
    let id = a.node.send_files_with(&peer, both.clone(), true).await.unwrap();
    assert_eq!(a.done(Some(&id)).await.state, TransferState::Done);
    let r2 = b.done(None).await;

    let dirs = batch_dirs(&b.inbox());
    assert_eq!(dirs.len(), 2, "две пачки — две папки: {:?}", walk(&b.inbox()));
    for d in &dirs {
        assert_eq!(std::fs::read(d.join("один.txt")).unwrap(), "один.txt".as_bytes());
        assert_eq!(std::fs::read(d.join("два.txt")).unwrap(), "два.txt".as_bytes());
    }
    // «Показать в папке» ведёт внутрь папки пачки.
    for r in [r1, r2] {
        let s = r.saved_to.unwrap();
        assert!(dirs.iter().any(|d| s.parent() == Some(d.as_path())), "{s:?}");
    }

    // Без режима пачки — по-старому, в общую папку.
    let id = a.node.send_files(&peer, both).await.unwrap();
    a.done(Some(&id)).await;
    assert!(b.inbox().join("один.txt").is_file());
    assert_eq!(batch_dirs(&b.inbox()).len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn canceled_batch_leaves_no_empty_dated_folder() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let src = a.src().join("огромный.bin");
    std::fs::File::create(&src).unwrap().set_len(3_000_000_000).unwrap();
    let id = a.node.send_files_with(&b.node.id(), vec![src], true).await.unwrap();
    a.wait(|e| matches!(e, Event::Transfer { transfer } if transfer.state == TransferState::Active && transfer.done > 0).then_some(())).await;
    a.node.cancel_transfer(&id);
    assert_eq!(a.done(Some(&id)).await.state, TransferState::Canceled);
    b.done(None).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(walk(&b.inbox()).is_empty(), "{:?}", walk(&b.inbox()));
}

/// Настоящий большой файл целиком через QUIC с проверкой содержимого.
/// Не входит в обычный прогон: `KOPIR_BIG_GB=10 cargo test -p kopir-core --release big_file -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn big_file_arrives_intact() {
    use std::io::{Read, Write};
    let gb: u64 = std::env::var("KOPIR_BIG_GB").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let src = a.src().join("большой.bin");
    // Неповторяющиеся данные: блок 1 МБ с номером в начале, чтобы перестановка или потеря куска не прошли.
    let want = {
        let mut f = std::io::BufWriter::new(std::fs::File::create(&src).unwrap());
        let mut h = blake3::Hasher::new();
        let mut block: Vec<u8> = (0..1024 * 1024u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
        for i in 0..gb * 1024 {
            block[..8].copy_from_slice(&i.to_le_bytes());
            f.write_all(&block).unwrap();
            h.update(&block);
        }
        f.flush().unwrap();
        h.finalize()
    };
    let t0 = std::time::Instant::now();
    let id = a.node.send_files(&b.node.id(), vec![src.clone()]).await.unwrap();
    let t = tokio::time::timeout(Duration::from_secs(3600), async {
        loop {
            if let Some(Event::Transfer { transfer }) = a.rx.recv().await {
                if transfer.id == id && transfer.state.finished() {
                    return transfer;
                }
            }
        }
    })
    .await
    .unwrap();
    let secs = t0.elapsed().as_secs_f64();
    assert_eq!(t.state, TransferState::Done, "{:?}", t.error);
    std::fs::remove_file(&src).unwrap();
    let got = b.inbox().join("большой.bin");
    let mut h = blake3::Hasher::new();
    let mut f = std::fs::File::open(&got).unwrap();
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    assert_eq!(h.finalize(), want, "содержимое совпало байт в байт");
    println!("{gb} ГБ за {secs:.0} с, {:.0} МБ/с", (gb * 1024) as f64 / secs);
}

fn walk(p: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    if let Ok(d) = std::fs::read_dir(p) {
        for e in d.flatten() {
            out.push(e.path());
            out.extend(walk(&e.path()));
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_from_either_side_leaves_no_debris() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let src = a.src().join("огромный.bin");
    let f = std::fs::File::create(&src).unwrap();
    f.set_len(3_000_000_000).unwrap();
    let peer = b.node.id();

    let mut last: Option<String> = None;
    for side in [0, 1] {
        let id = a.node.send_files(&peer, vec![src.clone()]).await.unwrap();
        a.wait(|e| matches!(e, Event::Transfer { transfer } if transfer.state == TransferState::Active && transfer.done > 0).then_some(())).await;
        let prev = last.clone();
        let rid = b.wait(|e| match e {
            Event::Transfer { transfer } if Some(&transfer.id) != prev.as_ref() && transfer.dir == Direction::In => Some(transfer.id.clone()),
            _ => None,
        }).await;
        last = Some(rid.clone());
        if side == 0 {
            a.node.cancel_transfer(&id);
        } else {
            b.node.cancel_transfer(&rid);
        }
        assert_eq!(a.done(Some(&id)).await.state, TransferState::Canceled);
        assert_eq!(b.done(Some(&rid)).await.state, TransferState::Canceled);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(walk(&b.inbox()).is_empty(), "после отмены {side}: {:?}", walk(&b.inbox()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn hostile_path_is_refused_before_anything_is_written() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let peer = b.node.id();
    let src = a.src().join("x");
    std::fs::write(&src, b"owned").unwrap();
    let conn = a.node.raw_conn(&peer).unwrap();
    let info = transfer::new_out_info(&peer, "x".into(), 1, 5);
    let items = vec![LocalItem { src: Some(src), offer: OfferItem { path: "../../evil.txt".into(), size: 5, dir: false, mtime: None } }];
    transfer::send(a.node.inner.clone(), conn, info, items, Default::default()).await;
    let t = a.done(None).await;
    assert_eq!(t.state, TransferState::Failed);
    assert!(t.error.unwrap().contains("недопустимые пути"));
    assert!(!b.dir.path().join("evil.txt").exists());
    assert!(walk(&b.inbox()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn hash_mismatch_drops_only_the_broken_file() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let peer = b.node.id();
    let bad = a.src().join("битый.bin");
    let good = a.src().join("целый.bin");
    std::fs::write(&bad, vec![7u8; 100]).unwrap();
    std::fs::write(&good, vec![9u8; 100]).unwrap();
    let conn = a.node.raw_conn(&peer).unwrap();
    let info = transfer::new_out_info(&peer, "2".into(), 2, 1200);
    let items = vec![
        // Объявлено больше, чем есть: файл «укоротился» во время передачи.
        LocalItem { src: Some(bad), offer: OfferItem { path: "битый.bin".into(), size: 1100, dir: false, mtime: None } },
        LocalItem { src: Some(good), offer: OfferItem { path: "целый.bin".into(), size: 100, dir: false, mtime: None } },
    ];
    transfer::send(a.node.inner.clone(), conn, info, items, Default::default()).await;
    assert_eq!(a.done(None).await.state, TransferState::Partial);
    assert_eq!(b.done(None).await.state, TransferState::Partial);
    assert!(!b.inbox().join("битый.bin").exists());
    assert_eq!(std::fs::read(b.inbox().join("целый.bin")).unwrap(), vec![9u8; 100]);
}

#[tokio::test(flavor = "multi_thread")]
async fn guest_session_asks_for_files_and_leaves_no_trace() {
    let mut a = node("Гость").await;
    let mut b = node("Хозяин").await;
    guest(&mut a, &mut b).await;
    let (aid, bid) = (a.node.id(), b.node.id());
    assert_eq!(b.peer(&aid).unwrap().kind, PeerKind::Guest);

    let src = a.src().join("фото.jpg");
    std::fs::write(&src, b"jpeg").unwrap();
    let id = a.node.send_files(&bid, vec![src.clone()]).await.unwrap();
    let offer = b.wait(|e| if let Event::Offer { transfer, .. } = e { Some(transfer.id.clone()) } else { None }).await;
    assert!(walk(&b.inbox()).is_empty(), "до согласия ничего не пишем");
    b.node.resolve_offer(&offer, false);
    assert_eq!(a.done(Some(&id)).await.state, TransferState::Rejected);

    let id = a.node.send_files(&bid, vec![src]).await.unwrap();
    let offer = b.wait(|e| if let Event::Offer { transfer, .. } = e { Some(transfer.id.clone()) } else { None }).await;
    b.node.resolve_offer(&offer, true);
    assert_eq!(a.done(Some(&id)).await.state, TransferState::Done);

    // Гость не может открыть ссылку у хозяина, лезть в буфер и заметки.
    let conn = a.node.raw_conn(&bid).unwrap();
    a.node.send_text(&bid, "https://example.com".into(), true).await.unwrap();
    let mut s = conn.open_uni().await.unwrap();
    proto::write_frame(&mut s, &proto::Msg::Clipboard { text: "вирус".into() }).await.unwrap();
    s.finish().unwrap();
    let got = b.wait(|e| match e {
        Event::OpenUrl { .. } => Some(false),
        Event::ClipboardIn { .. } => Some(false),
        Event::TextIn { .. } => Some(true),
        _ => None,
    }).await;
    assert!(got, "ссылка от гостя остаётся просто текстом");

    b.node.disconnect(&aid);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(b.peer(&aid).is_none());
    assert!(a.peer(&bid).is_none());
    assert!(b.node.timeline(&aid).is_empty(), "лента гостя стёрта");
    let saved = std::fs::read_to_string(b.dir.path().join("data/trusted.json")).unwrap_or_default();
    assert!(!saved.contains(&aid));
}

#[tokio::test(flavor = "multi_thread")]
async fn guest_can_be_declined() {
    let mut a = node("Гость").await;
    let mut b = node("Хозяин").await;
    a.node.guest_connect(&b.addr).unwrap();
    let req = b.wait(|e| if let Event::GuestRequest { req, .. } = e { Some(req.clone()) } else { None }).await;
    b.node.resolve_guest(&req, false);
    let ok = a.wait(|e| if let Event::GuestDone { ok, .. } = e { Some(*ok) } else { None }).await;
    assert!(!ok);
    assert!(b.peer(&a.node.id()).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn text_link_clipboard() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let (aid, bid) = (a.node.id(), b.node.id());

    a.node.send_text(&bid, "привет".into(), false).await.unwrap();
    let t = b.wait(|e| if let Event::TextIn { text, .. } = e { Some(text.clone()) } else { None }).await;
    assert_eq!(t, "привет");
    assert_eq!(b.node.timeline(&aid).len(), 1);
    assert_eq!(a.node.timeline(&bid).len(), 1);

    a.node.send_text(&bid, "https://bralin.kz/".into(), true).await.unwrap();
    let u = b.wait(|e| if let Event::OpenUrl { url, .. } = e { Some(url.clone()) } else { None }).await;
    assert_eq!(u, "https://bralin.kz/");
    a.node.send_text(&bid, "file:///etc/passwd".into(), true).await.unwrap();
    let txt = b.wait(|e| match e {
        Event::OpenUrl { .. } => Some(None),
        Event::TextIn { text, .. } => Some(Some(text.clone())),
        _ => None,
    }).await;
    assert_eq!(txt.as_deref(), Some("file:///etc/passwd"), "не-http никогда не открывается");

    // Буфер работает, только если включён на обеих сторонах.
    a.node.set_clipboard_sync(&bid, true);
    a.node.broadcast_clipboard("без согласия".into());
    tokio::time::sleep(Duration::from_millis(300)).await;
    b.node.set_clipboard_sync(&aid, true);
    a.node.broadcast_clipboard("с согласием".into());
    let c = b.wait(|e| if let Event::ClipboardIn { text, .. } = e { Some(text.clone()) } else { None }).await;
    assert_eq!(c, "с согласием");
}

#[tokio::test(flavor = "multi_thread")]
async fn notes_sync_live_and_after_reconnect() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    let before = a.node.note_save(None, "Список", "хлеб").unwrap();
    pair(&mut a, &mut b).await;
    b.wait(|e| matches!(e, Event::NotesChanged).then_some(())).await;
    assert_eq!(b.node.notes()[0].body, "хлеб");

    b.node.note_save(Some(before.id.clone()), "Список", "хлеб, молоко").unwrap();
    a.wait(|e| matches!(e, Event::NotesChanged).then_some(())).await;
    assert_eq!(a.node.notes()[0].body, "хлеб, молоко");

    b.node.note_delete(&before.id).unwrap();
    a.wait(|e| matches!(e, Event::NotesChanged).then_some(())).await;
    assert!(a.node.notes().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_conflict_keeps_both_versions() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let n = a.node.note_save(None, "План", "исходный").unwrap();
    b.wait(|e| matches!(e, Event::NotesChanged).then_some(())).await;

    let port: u16 = b.addr.rsplit(':').next().unwrap().parse().unwrap();
    b.node.shutdown();
    tokio::time::sleep(Duration::from_millis(300)).await;
    a.node.note_save(Some(n.id.clone()), "План", "правка на A").unwrap();
    let (node2, rx2) = Node::start(cfg(b.dir.path(), port)).await.unwrap();
    b.node = node2;
    b.rx = rx2;
    b.node.note_save(Some(n.id.clone()), "План", "правка на B").unwrap();
    for _ in 0..200 {
        if a.node.notes().len() == 2 && b.node.notes().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let bodies = |t: &T| {
        let mut v: Vec<_> = t.node.notes().into_iter().map(|n| n.body).collect();
        v.sort();
        v
    };
    assert_eq!(bodies(&a), vec!["правка на A", "правка на B"]);
    assert_eq!(bodies(&a), bodies(&b));
}

#[tokio::test(flavor = "multi_thread")]
async fn forgetting_unpairs_both_sides() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let (aid, bid) = (a.node.id(), b.node.id());
    a.node.forget(&bid).await;
    b.wait(|e| matches!(e, Event::Unpaired { .. }).then_some(())).await;
    assert!(b.peer(&aid).is_none());
    assert!(a.peer(&bid).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn speedtest_reports_both_directions() {
    let mut a = node("A").await;
    let mut b = node("B").await;
    pair(&mut a, &mut b).await;
    let r = a.node.speedtest(&b.node.id(), 1).await.unwrap();
    assert!(r.up_mbps > 1.0 && r.down_mbps > 1.0, "{r:?}");
    println!("loopback: {r:?}");
}

async fn http(from: Ipv4Addr, port: u16, head: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    sock.bind(SocketAddr::new(IpAddr::V4(from), 0)).unwrap();
    let mut s = sock.connect(SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    s.write_all(format!("{head}\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes()).await.unwrap();
    s.write_all(body).await.unwrap();
    let mut out = vec![];
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out);
    let status: u16 = text.split_whitespace().nth(1).unwrap().parse().unwrap();
    let at = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    (status, out[at..].to_vec())
}

#[tokio::test(flavor = "multi_thread")]
async fn guest_web_page_token_claim_upload_download() {
    let host = node("Хозяин").await;
    let shared = host.src().join("для гостя.txt");
    std::fs::write(&shared, "держи").unwrap();
    let info = host.node.guest_web_start(vec![shared], Some("127.0.0.1".into())).await.unwrap();
    assert!(info.qr_svg.contains("<svg"));
    let url = info.url.strip_prefix("http://127.0.0.1:").unwrap();
    let (port, rest) = url.split_once('/').unwrap();
    let port: u16 = port.parse().unwrap();
    let token = rest.trim_end_matches('/');
    let me = Ipv4Addr::new(127, 0, 0, 1);

    assert_eq!(http(me, port, "GET / HTTP/1.1", b"").await.0, 404);
    assert_eq!(http(me, port, "GET /deadbeef/ HTTP/1.1", b"").await.0, 404);
    let (st, page) = http(me, port, &format!("GET /{token}/ HTTP/1.1"), b"").await;
    assert_eq!(st, 200);
    assert!(String::from_utf8_lossy(&page).contains("Көпір"));
    assert_eq!(host.node.snapshot().guest.unwrap().claimed_by.as_deref(), Some("127.0.0.1"));

    // Ссылка, подсмотренная другим адресом, не работает.
    let other = Ipv4Addr::new(127, 0, 0, 2);
    assert_eq!(http(other, port, &format!("GET /{token}/state HTTP/1.1"), b"").await.0, 403);

    let (_, st_body) = http(me, port, &format!("GET /{token}/state HTTP/1.1"), b"").await;
    let v: serde_json::Value = serde_json::from_slice(&st_body).unwrap();
    assert_eq!(v["files"][0]["name"], "для гостя.txt");
    let fid = v["files"][0]["id"].as_str().unwrap();
    let (st, data) = http(me, port, &format!("GET /{token}/file/{fid} HTTP/1.1"), b"").await;
    assert_eq!((st, data.as_slice()), (200, "держи".as_bytes()));

    let (st, _) = http(me, port, &format!("POST /{token}/upload?name=..%2F..%2Fevil.txt&size=3 HTTP/1.1"), b"abc").await;
    assert_eq!(st, 204);
    assert_eq!(std::fs::read(host.inbox().join("evil.txt")).unwrap(), b"abc", "путь срезан до имени");
    assert!(!host.dir.path().join("evil.txt").exists());

    // Пачка с телефона: файлы с одной меткой в одной папке с датой, новая метка — новая папка.
    for (name, batch) in [("1.txt", "aaa"), ("2.txt", "aaa"), ("3.txt", "bbb")] {
        let (st, _) = http(me, port, &format!("POST /{token}/upload?name={name}&size=1&batch={batch} HTTP/1.1"), b"x").await;
        assert_eq!(st, 204);
    }
    let dirs = batch_dirs(&host.inbox());
    assert_eq!(dirs.len(), 2, "{:?}", walk(&host.inbox()));
    let names = |d: &Path| {
        let mut v: Vec<String> = std::fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        v.sort();
        v
    };
    let mut got: Vec<Vec<String>> = dirs.iter().map(|d| names(d)).collect();
    got.sort();
    assert_eq!(got, vec![vec!["1.txt".to_string(), "2.txt".to_string()], vec!["3.txt".to_string()]]);
    let rec = host.node.snapshot().guest.unwrap().received;
    assert!(rec.iter().all(|r| r.finished && r.path.is_file()), "путь для «Показать в папке» указывает на файл");
    // Метка с мусором игнорируется: файл ложится в общую папку, а не куда-то наружу.
    let (st, _) = http(me, port, &format!("POST /{token}/upload?name=4.txt&size=1&batch=..%2F..%2Fx HTTP/1.1"), b"x").await;
    assert_eq!(st, 204);
    assert!(host.inbox().join("4.txt").is_file());

    let (st, _) = http(me, port, &format!("POST /{token}/text HTTP/1.1"), "ссылка".as_bytes()).await;
    assert_eq!(st, 204);
    assert_eq!(host.node.snapshot().guest.unwrap().texts[0].text, "ссылка");

    host.node.guest_web_stop();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err(), "сервер закрыт");
}

#[tokio::test(flavor = "multi_thread")]
async fn sender_changes_mind_while_the_offer_is_open() {
    let mut a = node("Гость").await;
    let mut b = node("Хозяин").await;
    guest(&mut a, &mut b).await;
    let src = a.src().join("x.bin");
    std::fs::write(&src, b"123").unwrap();
    let id = a.node.send_files(&b.node.id(), vec![src]).await.unwrap();
    let rid = b.wait(|e| if let Event::Offer { transfer, .. } = e { Some(transfer.id.clone()) } else { None }).await;
    a.node.cancel_transfer(&id);
    assert_eq!(a.done(Some(&id)).await.state, TransferState::Canceled);
    assert_eq!(b.done(Some(&rid)).await.state, TransferState::Canceled);
}

#[tokio::test(flavor = "multi_thread")]
async fn silent_stranger_does_not_hold_the_pairing_slot() {
    // Второй запрос отказывает, пока первый ждёт; после отмены слот свободен.
    let mut a = node("A").await;
    let mut b = node("B").await;
    let mut c = node("C").await;
    let r1 = a.node.pair(&b.addr).unwrap();
    let srv = b.wait(|e| if let Event::PairShowCode { req, .. } = e { Some(req.clone()) } else { None }).await;
    c.node.pair(&b.addr).unwrap();
    let reason = c.wait(|e| if let Event::PairDone { reason, .. } = e { Some(reason.clone()) } else { None }).await;
    assert!(reason.unwrap().contains("не принимает"));
    b.node.cancel_pair(&srv);
    a.node.submit_code(&r1, Some("123456".into()));
    assert!(!a.wait(|e| if let Event::PairDone { ok, .. } = e { Some(*ok) } else { None }).await);
    tokio::time::sleep(Duration::from_millis(5200)).await; // пауза на один IP
    c.node.pair(&b.addr).unwrap();
    b.wait(|e| matches!(e, Event::PairShowCode { .. }).then_some(())).await;
}

/// То же, что делает `kopir --mcp`: запрос к запущенному приложению через `control.json`.
async fn ask(dir: &Path, r: control::Request) -> Result<serde_json::Value> {
    let d = dir.join("data");
    tokio::task::spawn_blocking(move || control::call(&d, &r)).await.unwrap()
}

fn send_req(to: Option<&str>, paths: Vec<PathBuf>, text: Option<&str>, open: bool) -> control::Request {
    control::Request::Send(control::SendRequest { to: to.map(Into::into), paths, text: text.map(Into::into), open })
}

#[tokio::test(flavor = "multi_thread")]
async fn control_channel_lists_devices_and_sends() {
    let mut a = node("A").await;
    let mut b = node("Ноутбук").await;
    pair(&mut a, &mut b).await;
    let dir = a.dir.path().to_path_buf();
    assert!(ask(&dir, control::Request::Devices).await.unwrap_err().to_string().contains("не запущен"));
    control::start(a.node.clone()).await.unwrap();

    let d = ask(&dir, control::Request::Devices).await.unwrap();
    assert_eq!(d["devices"][0]["name"], "Ноутбук");
    assert_eq!(d["devices"][0]["online"], true);

    let want = write_tree(&a.src());
    let r = ask(&dir, send_req(Some("ноутбук"), vec![a.src().join("папка")], Some("привет"), false)).await.unwrap();
    assert_eq!(r["files"]["state"], "done", "{r}");
    assert_eq!(r["text"], "sent");
    for (rel, data) in &want {
        assert_eq!(&std::fs::read(b.inbox().join(rel)).unwrap(), data, "{rel}");
    }
    assert_eq!(b.wait(|e| if let Event::TextIn { text, .. } = e { Some(text.clone()) } else { None }).await, "привет");

    ask(&dir, send_req(None, vec![], Some("https://bralin.kz/"), true)).await.unwrap();
    b.wait(|e| matches!(e, Event::OpenUrl { .. }).then_some(())).await;

    // Ошибка в любом поле — ничего не отправлено, даже текст.
    let before = a.node.timeline(&b.node.id()).len();
    let bad = [
        send_req(None, vec![], None, false),
        send_req(None, vec!["папка".into()], Some("x"), false),
        send_req(None, vec![a.src().join("нет такого")], Some("x"), false),
        send_req(None, vec![], Some("не ссылка"), true),
        send_req(Some("Чужой"), vec![], Some("x"), false),
    ];
    for r in bad {
        let what = format!("{r:?}");
        assert!(ask(&dir, r).await.is_err(), "{what}");
    }
    assert_eq!(a.node.timeline(&b.node.id()).len(), before);

    a.node.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(ask(&dir, control::Request::Devices).await.unwrap_err().to_string().contains("не запущен"));
}

#[tokio::test(flavor = "multi_thread")]
async fn control_channel_ignores_callers_without_the_token() {
    let a = node("A").await;
    control::start(a.node.clone()).await.unwrap();
    let ep: serde_json::Value = serde_json::from_slice(&std::fs::read(a.dir.path().join("data/control.json")).unwrap()).unwrap();
    let port = ep["port"].as_u64().unwrap() as u16;
    let zeros = format!("{}\n{{\"cmd\":\"devices\"}}\n", "0".repeat(32));
    for msg in ["POST / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n{\"cmd\":\"devices\"}\n", "\n{\"cmd\":\"devices\"}\n", zeros.as_str()] {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(msg.as_bytes()).await.unwrap();
        let mut got = vec![];
        let _ = s.read_to_end(&mut got).await;
        assert!(got.is_empty(), "{msg}");
    }
}

/// Как на Android: у файлов нет путей, только адреса, которые открывает сама система.
struct FakeContent(PathBuf);

impl kopir_core::source::FileSource for FakeContent {
    fn expand(&self, path: &Path) -> Option<Result<Vec<LocalItem>>> {
        let p = path.to_str()?.strip_prefix("content://")?;
        let item = |path: &str, src: &str| LocalItem {
            src: Some(PathBuf::from(format!("content://{src}"))),
            offer: OfferItem { path: path.into(), size: std::fs::metadata(self.0.join(src)).map(|m| m.len()).unwrap_or(0), dir: false, mtime: Some(1_700_000_000_000) },
        };
        Some(match p {
            "tree" => Ok(vec![
                LocalItem { src: None, offer: OfferItem { path: "Камера".into(), size: 0, dir: true, mtime: None } },
                item("Камера/фото.jpg", "1"),
                item("Камера/видео.mp4", "2"),
            ]),
            "1" => Ok(vec![item("фото.jpg", "1")]),
            _ => Err(Error::Msg("нет доступа к файлу".into())),
        })
    }
    fn open(&self, path: &Path) -> Option<std::io::Result<std::fs::File>> {
        Some(std::fs::File::open(self.0.join(path.to_str()?.strip_prefix("content://")?)))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_without_paths_come_from_the_source() {
    let store = TempDir::new().unwrap();
    std::fs::write(store.path().join("1"), b"jpeg").unwrap();
    let video: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
    std::fs::write(store.path().join("2"), &video).unwrap();

    let dir = TempDir::new().unwrap();
    let port = free_port();
    let mut c = cfg(dir.path(), port);
    c.default_name = Some("Телефон".into());
    c.source = Some(std::sync::Arc::new(FakeContent(store.path().to_path_buf())));
    let (n, rx) = Node::start(c).await.unwrap();
    let mut a = T { node: n, rx, dir, addr: format!("127.0.0.1:{port}") };
    assert_eq!(a.node.snapshot().settings.name, "Телефон");
    let mut b = node("ПК").await;
    pair(&mut a, &mut b).await;
    let peer = b.node.id();

    let id = a.node.send_files(&peer, vec!["content://tree".into()]).await.unwrap();
    let t = a.done(Some(&id)).await;
    assert_eq!((t.state, t.title.as_str(), t.files), (TransferState::Done, "Камера", 2), "{:?}", t.error);
    b.done(None).await;
    assert_eq!(std::fs::read(b.inbox().join("Камера/фото.jpg")).unwrap(), b"jpeg");
    assert_eq!(std::fs::read(b.inbox().join("Камера/видео.mp4")).unwrap(), video);

    // Обычный путь рядом с адресом работает как прежде.
    let plain = a.src().join("заметка.txt");
    std::fs::write(&plain, b"text").unwrap();
    let id = a.node.send_files(&peer, vec!["content://1".into(), plain]).await.unwrap();
    let t = a.done(Some(&id)).await;
    assert_eq!((t.state, t.title.as_str()), (TransferState::Done, "2 файла"));
    b.done(None).await;
    assert_eq!(std::fs::read(b.inbox().join("фото.jpg")).unwrap(), b"jpeg");
    assert_eq!(std::fs::read(b.inbox().join("заметка.txt")).unwrap(), b"text");

    let e = a.node.send_files(&peer, vec!["content://нет".into()]).await.unwrap_err();
    assert!(e.to_string().contains("нет доступа"), "{e}");
}
