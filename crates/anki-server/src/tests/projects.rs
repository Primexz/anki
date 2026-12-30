use super::*;

#[tokio::test]
async fn project_routes_check_owner_before_input_and_support_same_origin_sessions() {
    let f = Fixture::new().await;
    let credential = f
        .owner("POST", "/admin/credentials", json!({"name":"tester"}))
        .await;
    let agent = credential["token"].as_str().unwrap();
    let (_, project) = f
        .send(
            "POST",
            "/projects",
            agent,
            json!({"name":"Alpha"}),
            &[],
            200,
        )
        .await;
    let id = project["id"].as_str().unwrap();
    let path = format!("/projects/{id}");
    let preview = format!("{path}/deletion-preview");
    let (headers, _) = f
        .send(
            "POST",
            "/session",
            "",
            json!({"token":f.owner}),
            &[("origin", ORIGIN)],
            200,
        )
        .await;
    let cookie = headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    for (method, url) in [("PATCH", &path), ("GET", &preview), ("DELETE", &path)] {
        for (token, status) in [("", 401), (agent, 403)] {
            f.send(method, url, token, Value::Null, &[], status).await;
        }
        if method != "GET" {
            f.send(method, url, "", Value::Null, &[("cookie", cookie)], 403)
                .await;
        }
    }
    let old = f.owner("GET", &preview, Value::Null).await;
    let counts = json!({"active":0,"archived":0,"superseded":0,"total":0});
    assert_eq!(old["counts"], counts);
    let auth = [("origin", ORIGIN), ("cookie", cookie)];
    let (_, rename) = f
        .send(
            "PATCH",
            &path,
            "",
            json!({"name":"  ALPHA  ","expected_name":"Alpha"}),
            &auth,
            200,
        )
        .await;
    assert_eq!(rename, json!({"id":id,"name":"ALPHA"}));
    let (_, stale) = f
        .send(
            "DELETE",
            &path,
            &f.owner,
            json!({
                "confirm_name":"Alpha","preview_token":old["preview_token"]
            }),
            &[],
            409,
        )
        .await;
    assert_eq!(stale["error"]["code"], "stale_preview");
    let (_, fresh) = f.send("GET", &preview, "", Value::Null, &auth, 200).await;
    assert_eq!(
        fresh,
        json!({"id":id,"name":"ALPHA","counts":counts,"preview_token":fresh["preview_token"]})
    );
    let body = json!({"confirm_name":"ALPHA","preview_token":fresh["preview_token"]});
    let (_, deleted) = f.send("DELETE", &path, "", body.clone(), &auth, 200).await;
    assert_eq!(deleted, json!({"id":id,"counts":counts,"deleted":true}));
    f.send("DELETE", &path, &f.owner, body, &[], 404).await;
    f.send("GET", &preview, &f.owner, Value::Null, &[], 404)
        .await;
}

#[tokio::test]
async fn invalid_project_requests_cannot_override_scope_or_confirmations() {
    let f = Fixture::new().await;
    let project = f.owner("POST", "/projects", json!({"name":"Shared"})).await;
    let path = format!("/projects/{}", project["id"].as_str().unwrap());
    let preview = format!("{path}/deletion-preview");
    let before = f.owner("GET", &preview, Value::Null).await;
    let token = before["preview_token"].as_str().unwrap();
    for body in [
        json!({"name":"New"}),
        json!({"expected_name":"Shared","name":null}),
        json!({"expected_name":"Shared","name":"New","id":"other"}),
        json!({"expected_name":"Shared","name":"New","unknown":false}),
    ] {
        f.send("PATCH", &path, &f.owner, body, &[], 400).await;
    }
    for body in [
        Value::Null,
        json!({"confirm_name":"Shared"}),
        json!({"preview_token":token}),
        json!({"confirm_name":"Shared","preview_token":null}),
        json!({"confirm_name":"Shared","preview_token":""}),
        json!({"confirm_name":"shared","preview_token":token}),
        json!({"confirm_name":"Shared","preview_token":token,"owner":true}),
        json!({"confirm_name":"Shared","preview_token":token,"project_id":null}),
    ] {
        f.send("DELETE", &path, &f.owner, body, &[], 400).await;
    }
    for (method, body) in [
        (
            "PATCH",
            r#"{"name":"Bad","name":"New","expected_name":"Shared"}"#.to_string(),
        ),
        (
            "DELETE",
            format!(
                r#"{{"confirm_name":"wrong","confirm_name":"Shared","preview_token":"{token}"}}"#
            ),
        ),
        (
            "DELETE",
            format!(
                r#"{{"confirm_name":"Shared","preview_token":"bad","preview_token":"{token}"}}"#
            ),
        ),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(format!("/api/1.0{path}"))
            .header(header::HOST, HOST)
            .header(header::AUTHORIZATION, format!("Bearer {}", f.owner))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        assert_eq!(
            api::router(f.app.clone())
                .oneshot(req)
                .await
                .unwrap()
                .status(),
            400
        );
    }
    f.send(
        "GET",
        &format!("{preview}?project=invalid"),
        &f.owner,
        Value::Null,
        &[],
        400,
    )
    .await;
    f.send(
        "GET",
        "/projects/Shared/deletion-preview",
        &f.owner,
        Value::Null,
        &[],
        404,
    )
    .await;
    f.send(
        "GET",
        "/projects/bad.id/deletion-preview",
        &f.owner,
        Value::Null,
        &[],
        400,
    )
    .await;
    assert_eq!(f.owner("GET", &preview, Value::Null).await, before);
}

#[tokio::test]
async fn historical_restore_requires_consent_before_using_shared_scope() {
    let f = Fixture::new().await;
    let project = f
        .owner("POST", "/projects", json!({"name":"Previous"}))
        .await;
    let id = project["id"].as_str().unwrap();
    let (_, m) = f
        .send(
            "POST",
            "/memories",
            &f.owner,
            json!({
                "project_id":id,"title":"Previous","content":"Previous body"
            }),
            &[("idempotency-key", &Uuid::new_v4().to_string())],
            200,
        )
        .await;
    let memory = format!("/memories/{}", m["id"].as_str().unwrap());
    f.send(
        "PATCH",
        &memory,
        &f.owner,
        json!({"content":"New","project_id":null}),
        &[("if-match", "\"1\"")],
        200,
    )
    .await;
    let p = f
        .owner(
            "GET",
            &format!("/projects/{id}/deletion-preview"),
            Value::Null,
        )
        .await;
    f.owner(
        "DELETE",
        &format!("/projects/{id}"),
        json!({"confirm_name":"Previous","preview_token":p["preview_token"]}),
    )
    .await;
    let path = format!("{memory}/restore");
    let headers = [("if-match", "\"2\"")];
    let (_, err) = f
        .send(
            "POST",
            &path,
            &f.owner,
            json!({"revision":1}),
            &headers,
            409,
        )
        .await;
    assert_eq!(err["error"]["code"], "restore_project_missing");
    for invalid in [
        json!({"keep_current_project":true}),
        json!({"keep_current_project":false}),
        json!({"revision":1,"keep_current_project":"true"}),
        json!({"revision":1,"keep_current_project":null}),
    ] {
        f.send("POST", &path, &f.owner, invalid, &headers, 400)
            .await;
    }
    let keep = json!({"revision":1,"keep_current_project":true});
    f.send("POST", &path, &f.owner, keep.clone(), &[], 428)
        .await;
    let (_, restored) = f.send("POST", &path, &f.owner, keep, &headers, 200).await;
    assert_eq!(restored["project_id"], Value::Null);
    assert_eq!(restored["content"], "Previous body");
    assert_eq!(restored["revision"], 3);
}

#[tokio::test]
async fn openapi_describes_project_requests_responses_and_restore_conflicts() {
    let doc = docs::openapi().await.0;
    let path = &doc["paths"]["/api/1.0/projects/{id}"];
    let preview = &doc["paths"]["/api/1.0/projects/{id}/deletion-preview"]["get"];
    for (op, fields, response) in [
        (
            &path["patch"],
            json!(["name", "expected_name"]),
            json!(["id", "name"]),
        ),
        (
            preview,
            Value::Null,
            json!(["id", "name", "counts", "preview_token"]),
        ),
        (
            &path["delete"],
            json!(["confirm_name", "preview_token"]),
            json!(["id", "deleted", "counts"]),
        ),
    ] {
        assert!(op["summary"].as_str().unwrap().contains("owner only"));
        assert_eq!(op["security"], json!([{"bearer":[]},{"session":[]}]));
        assert_eq!(op["parameters"].as_array().unwrap().len(), 1);
        assert_eq!(op["parameters"][0]["in"], "path");
        assert_eq!(op["parameters"][0]["required"], true);
        assert!(op["responses"]["403"].is_object());
        if fields.is_null() {
            assert!(op.get("requestBody").is_none());
        } else {
            assert_eq!(op["requestBody"]["required"], true);
            let input = &op["requestBody"]["content"]["application/json"]["schema"];
            assert_eq!(input["required"], fields);
            assert_eq!(input["additionalProperties"], false);
            assert!(op["responses"]["409"].is_object());
            assert!(op["responses"]["503"].is_object());
        }
        let output = &op["responses"]["200"]["content"]["application/json"]["schema"];
        assert_eq!(output["required"], response);
        if response.as_array().unwrap().len() > 2 {
            let counts = &output["properties"]["counts"];
            assert_eq!(
                counts["required"],
                json!(["active", "archived", "superseded", "total"])
            );
            for name in counts["required"].as_array().unwrap() {
                let schema = &counts["properties"][name.as_str().unwrap()];
                assert_eq!(schema["type"], "integer");
                assert_eq!(schema["minimum"], 0);
            }
        }
    }
    let restore = &doc["paths"]["/api/1.0/memories/{id}/restore"]["post"];
    let schema = &restore["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(
        schema["properties"]["keep_current_project"]["type"],
        "boolean"
    );
    assert_eq!(
        schema["dependentRequired"]["keep_current_project"],
        json!(["revision"])
    );
    assert!(
        restore["responses"]["409"]
            .to_string()
            .contains("restore_project_missing")
    );
}
