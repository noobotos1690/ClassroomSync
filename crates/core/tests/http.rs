//! Google's API misbehaving: silent, dropping the connection, blocked by the school.

use classroom_core::auth::{self, Session};
use classroom_core::google::{Endpoints, Google, agent, list_courses};
use classroom_core::{Error, Stop};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

/// One entry per connection: None = never answer, "" = hang up, else "status body".
fn api(answers: Vec<Option<&'static str>>, stop: &Stop) -> Google {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}/", l.local_addr().unwrap().port());
    std::thread::spawn(move || {
        let mut silent = vec![];
        for a in answers {
            let (mut s, _) = l.accept().unwrap();
            let _ = s.read(&mut [0u8; 4096]);
            match a {
                None => silent.push(s),
                Some("") => {}
                Some(a) => {
                    let (status, body) = a.split_once(' ').unwrap();
                    let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                }
            }
        }
        std::thread::sleep(Duration::from_secs(30)); // keep the silent ones open
    });
    let ep = Endpoints { classroom: base.clone(), drive: base.clone(), userinfo: base };
    Google::with_endpoints(Session::with_access_token("t", agent()).stop(stop), ep)
}

#[test]
fn stop_ends_a_request_google_never_answers() {
    let (stop, start) = (Stop::new(), Instant::now());
    let g = api(vec![None], &stop);
    let s2 = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        s2.set();
    });
    assert!(matches!(list_courses(&g, false), Err(Error::Cancelled)));
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn a_dropped_connection_is_tried_once_more() {
    let ok = r#"200 {"courses": [{"id": "1", "name": "A"}]}"#;
    assert_eq!(list_courses(&api(vec![Some(""), Some(ok)], &Stop::new()), false).unwrap().len(), 1);
    let e = list_courses(&api(vec![Some(""), Some(""), Some(ok)], &Stop::new()), false).unwrap_err();
    assert!(matches!(e, Error::Net(_)), "{e}");
}

#[test]
fn no_internet_says_so() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}/", l.local_addr().unwrap().port());
    drop(l); // nobody listens there now
    let ep = Endpoints { classroom: base.clone(), drive: base.clone(), userinfo: base };
    let e = list_courses(&Google::with_endpoints(Session::with_access_token("t", agent()), ep), false).unwrap_err();
    assert!(e.to_string().starts_with("No internet"), "{e}");
}

#[test]
fn a_blocked_account_is_explained() {
    let blocked = r#"403 {"error": {"code": 403, "message": "@ClassroomDisabled The user is not permitted to access Classroom.", "status": "PERMISSION_DENIED"}}"#;
    let e = list_courses(&api(vec![Some(blocked)], &Stop::new()), false).unwrap_err();
    assert!(e.is_setup() && e.to_string().starts_with(auth::BLOCKED), "{e}");
}
