use super::*;

fn token_response() -> TokenReply {
    TokenReply {
        access_token: "synthetic-new-access".into(),
        refresh_token: Some("synthetic-new-refresh".into()),
        id_token: None,
        scope: None,
        expires_in: 3600,
        token_type: Some("Bearer".into()),
    }
}
fn expired() -> Registration {
    Registration {
        host: ISSUER.into(),
        client: "test-cli".into(),
        subject_hash: subject_hash("local-test"),
        tokens: Some(Tokens {
            access: "synthetic-old-access".into(),
            refresh: "synthetic-old-refresh".into(),
            id: "synthetic-id".into(),
            scope: DIRECT.into(),
            expires: 1,
        }),
    }
}
#[cfg(windows)]
impl Auth {
    pub(crate) fn signed_in_fixture(root: &Path) -> Result<Self> {
        let auth = Self::new(root, "fixture", client()?)?;
        auth.save(&expired())?;
        Ok(auth)
    }
}
#[test]
fn token_rotation_and_scope() -> Result<()> {
    let r = expired();
    let old = r.active()?;
    let mut reply = token_response();
    reply.refresh_token = None;
    let retained = reply.tokens(Some(old))?;
    assert_eq!(retained.refresh, old.refresh);
    assert_eq!(retained.scope, DIRECT);
    assert!(retained.expires > now() + 3500);
    let mut bad = token_response();
    bad.scope = Some(format!("{DIRECT}-extra"));
    assert!(bad.tokens(Some(old)).is_err());
    let mut bad = token_response();
    bad.expires_in = 0;
    assert!(bad.tokens(Some(old)).is_err());
    let mut bad = token_response();
    bad.token_type = Some("Unknown".into());
    assert!(bad.tokens(Some(old)).is_err());
    assert!(token_response().tokens(None).is_err());
    Ok(())
}

#[cfg_attr(target_os = "linux", ignore = "需要可用的 Linux 密钥环或 WSL DPAPI")]
#[tokio::test]
async fn sealed_refresh_and_local_logout() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let net = client()?;
    for label in ["", "../other", "a/b", "A"] {
        assert!(Auth::new(dir.path(), label, net.clone()).is_err());
    }
    let auth = Auth::new(dir.path(), "local-test", net)?;
    assert!(auth.logout().await?);
    let r = expired();
    auth.save(&r)?;
    assert!(!fs::read(auth.path())?.windows(9).any(|s| s == b"synthetic"));
    assert!(
        auth.access_with("different", async |_, _| panic!("mismatched account"))
            .await
            .is_err()
    );
    let guard = auth.account_lock()?;
    assert!(
        tokio::time::timeout(Duration::from_millis(20), auth.refresh_lock())
            .await
            .is_err()
    );
    drop(guard);
    let key = r.key();
    let (result, concurrent) = tokio::try_join!(
        biased;
        auth.access_with(&key, async |client, refresh| {
            assert_eq!(client, "test-cli");
            assert_eq!(refresh, "synthetic-old-refresh");
            tokio::task::yield_now().await;
            Ok(token_response())
        }),
        auth.access_with(&key, async |_, _| panic!("重复刷新")),
    )?;
    assert_eq!(result.as_str(), "synthetic-new-access");
    assert_eq!(concurrent.as_str(), result.as_str());
    let again = auth
        .access_with(&r.key(), async |_, _| panic!("must reuse cached token"))
        .await?;
    assert_eq!(result.as_str(), again.as_str());
    assert!(
        !auth
            .logout_with(async |_, refresh| {
                assert_eq!(refresh, "synthetic-new-refresh");
                false
            })
            .await?
    );
    assert!(!auth.signed_in()?);
    assert_eq!(auth.read()?.key(), r.key());
    assert!(auth.logout().await?);
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn distinguish_network_failure_from_invalid_grant() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let auth = Auth::new(dir.path(), "isolated", client()?)?;
    let r = expired();
    auth.save(&r)?;
    assert!(
        auth.access_with(&r.key(), async |_, _| bail!("synthetic offline"))
            .await
            .is_err()
    );
    assert!(auth.signed_in()?);
    assert!(
        auth.access_with(&r.key(), async |_, _| Err(ExpiredGrant.into()))
            .await
            .is_err()
    );
    assert!(!auth.signed_in()?);
    assert_eq!(r.key(), auth.read()?.key());
    Ok(())
}
