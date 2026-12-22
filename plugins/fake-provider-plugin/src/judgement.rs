//! Fake judgement provider for exercising the shared service contract independently of Jev.

use bcode_model::judgement::{
    self, Answer, Model, ModelList, ProviderRequest, Question, QuestionKind, Response, Usage,
};
use bcode_model::judgement::{provider_contract, verification_contract};
use bmux_plugin_sdk::author::{self, Call, Error};
use std::collections::BTreeMap;

fn yes_no_probabilities(request: &ProviderRequest) -> Result<BTreeMap<String, f64>, &'static str> {
    let setting = request
        .provider_context
        .settings
        .get("fake_judgement_yes_no_probabilities");
    let environment = request
        .provider_context
        .env
        .get("FAKE_JUDGEMENT_YES_NO_PROBABILITIES");
    if let (Some(setting), Some(environment)) = (setting, environment)
        && setting != environment
    {
        return Err("conflicting fake probability configuration");
    }
    let Some(encoded) = setting.or(environment) else {
        return Ok(BTreeMap::new());
    };
    if encoded.len() > judgement::MAX_REQUEST_BYTES {
        return Err("fake probabilities exceed size limit");
    }
    let values: BTreeMap<String, f64> = serde_json::from_str(encoded)
        .map_err(|_| "fake probabilities must be a JSON object of numbers")?;
    if values.iter().any(|(id, probability)| {
        !probability.is_finite()
            || !(0.0..=1.0).contains(probability)
            || !matches!(
                request.judgement.questions.get(id),
                Some(Question::YesNo { .. })
            )
    }) {
        return Err(
            "fake probabilities require known YesNo question IDs and finite values in [0,1]",
        );
    }
    Ok(values)
}

fn refuse_cancelled(cx: &Call) -> author::Result<()> {
    if cx
        .cancellation()
        .is_some_and(bmux_plugin_sdk::ServiceCancellation::is_cancelled)
    {
        return Err(Error::service(
            "cancelled",
            "judgement invocation cancelled",
        ));
    }
    Ok(())
}

impl verification_contract::v1::JudgementVerification for crate::FakeProviderPlugin {
    fn verify(
        &self,
        cx: &Call,
        request: judgement::VerificationRequest,
    ) -> impl Future<Output = author::Result<judgement::VerificationResult>> + Send {
        std::future::ready(refuse_cancelled(cx).map(|()| verify(&request)))
    }
}

impl provider_contract::v1::JudgementModelProvider for crate::FakeProviderPlugin {
    fn models(
        &self,
        cx: &Call,
        _context: bcode_model::ProviderRequestContext,
    ) -> impl Future<Output = author::Result<ModelList>> + Send {
        std::future::ready(refuse_cancelled(cx).map(|()| listing()))
    }

    fn judge(
        &self,
        cx: &Call,
        request: ProviderRequest,
    ) -> impl Future<Output = author::Result<Response>> + Send {
        std::future::ready(refuse_cancelled(cx).and_then(|()| judge(&request)))
    }
}

fn verify(request: &judgement::VerificationRequest) -> judgement::VerificationResult {
    let authenticated = request.provider_context.auth.is_some();
    judgement::VerificationResult {
        method: judgement::VerificationMethod::AuthenticatedDiscovery,
        authentication: if authenticated {
            judgement::AuthenticationStatus::Accepted
        } else {
            judgement::AuthenticationStatus::Unknown
        },
        model: if authenticated && request.model_id == "fake-judgement" {
            judgement::ModelReadiness::Ready
        } else {
            judgement::ModelReadiness::Unavailable
        },
    }
}

fn judge(envelope: &ProviderRequest) -> author::Result<Response> {
    let model = listing();
    let Ok(selected) = judgement::select_supported_model(&envelope.judgement, &model) else {
        return Err(Error::service(
            "unsupported_question",
            "question not supported",
        ));
    };
    if envelope.provider_context.auth.is_none() {
        return Err(Error::service(
            "auth_required",
            "provider credentials required",
        ));
    }
    let probabilities = yes_no_probabilities(envelope)
        .map_err(|message| Error::service("invalid_fake_probabilities", message))?;
    let answers = envelope
        .judgement
        .questions
        .iter()
        .map(|(id, question)| {
            let answer = match question {
                Question::Choice { options, .. } => Answer::Choice {
                    selected: options.keys().next().cloned().unwrap_or_default(),
                    probabilities: None,
                    confidence: None,
                },
                Question::Score { .. } => Answer::Score {
                    value: 0.0,
                    probabilities: None,
                    confidence: None,
                },
                Question::YesNo { .. } => Answer::YesNo {
                    probability: probabilities.get(id).copied().unwrap_or(0.75),
                },
            };
            (id.clone(), answer)
        })
        .collect();
    let result = Response {
        answers,
        usage: Some(Usage {
            input_tokens: 1,
            output_tokens: 0,
        }),
    };
    if judgement::validate_response(&envelope.judgement, selected, &result).is_err() {
        return Err(Error::service("invalid_answer", "invalid judgement answer"));
    }
    Ok(result)
}

fn listing() -> ModelList {
    ModelList {
        provider_id: "bcode.fake-provider".into(),
        question_kinds: vec![
            QuestionKind::Choice,
            QuestionKind::Score,
            QuestionKind::YesNo,
        ],
        models: vec![Model {
            model_id: "fake-judgement".into(),
            question_kinds: vec![
                QuestionKind::Choice,
                QuestionKind::Score,
                QuestionKind::YesNo,
            ],
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probability_request() -> ProviderRequest {
        ProviderRequest {
            judgement: judgement::Request {
                model_id: "fake-judgement".into(),
                state: judgement::State::Text("synthetic".into()),
                questions: BTreeMap::from([(
                    "yes".into(),
                    Question::YesNo {
                        instructions: "True?".into(),
                    },
                )]),
            },
            provider_context: bcode_model::ProviderRequestContext {
                auth: Some(bcode_model::ProviderAuthContext::default()),
                ..Default::default()
            },
        }
    }

    #[test]
    fn opted_in_yes_no_probabilities_preserve_default_and_boundaries() {
        let mut request = probability_request();
        for value in [None, Some(0.0), Some(1.0), Some(0.1)] {
            if let Some(value) = value {
                request.provider_context.settings.insert(
                    "fake_judgement_yes_no_probabilities".into(),
                    serde_json::json!({"yes":value}).to_string(),
                );
            }
            let response = judge(&request).unwrap();
            let Answer::YesNo { probability } = response.answers["yes"] else {
                panic!("expected YesNo")
            };
            assert!((probability - value.unwrap_or(0.75)).abs() < f64::EPSILON);
        }
    }

    #[test]
    fn opted_in_yes_no_probabilities_accept_owned_profile_env_and_reject_conflicts() {
        let mut request = probability_request();
        request.provider_context.env.insert(
            "FAKE_JUDGEMENT_YES_NO_PROBABILITIES".into(),
            r#"{"yes":0.1}"#.into(),
        );
        assert!((yes_no_probabilities(&request).unwrap()["yes"] - 0.1).abs() < f64::EPSILON);
        request.provider_context.settings.insert(
            "fake_judgement_yes_no_probabilities".into(),
            r#"{"yes":0.9}"#.into(),
        );
        assert!(yes_no_probabilities(&request).is_err());
    }

    #[test]
    fn opted_in_yes_no_probabilities_reject_invalid_values_and_targets() {
        let mut request = probability_request();
        request.judgement.questions.insert(
            "choice".into(),
            Question::Choice {
                instructions: "Pick".into(),
                options: BTreeMap::from([("a".into(), "A".into())]),
            },
        );
        for invalid in [
            r#"{"yes":-0.1}"#,
            r#"{"yes":1.1}"#,
            r#"{"yes":null}"#,
            r#"{"yes":1e999}"#,
            r#"{"unknown":0.5}"#,
            r#"{"choice":0.5}"#,
            "[]",
        ] {
            request
                .provider_context
                .settings
                .insert("fake_judgement_yes_no_probabilities".into(), invalid.into());
            assert!(yes_no_probabilities(&request).is_err());
        }
    }

    #[test]
    fn a_cancelled_judgement_call_is_refused() {
        use provider_contract::v1::JudgementModelProvider as _;
        let cancellation = bmux_plugin_sdk::ServiceCancellation::new();
        cancellation.cancel();
        let provider = crate::FakeProviderPlugin::default();
        let cx = Call::from_invocation(bmux_plugin_sdk::definition::PluginCallContext {
            callback_execution: None,
            invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
            cancellation,
            host_services: None,
        });
        let refused = futures::executor::block_on(provider.judge(&cx, probability_request()))
            .expect_err("cancelled before it started");
        assert_eq!(refused.message, "judgement invocation cancelled");
    }

    #[test]
    fn verification_is_typed_and_missing_auth_is_not_ready() {
        for authenticated in [false, true] {
            let result = verify(&judgement::VerificationRequest {
                model_id: "fake-judgement".into(),
                provider_context: bcode_model::ProviderRequestContext {
                    auth: authenticated.then(bcode_model::ProviderAuthContext::default),
                    ..Default::default()
                },
            });
            assert_eq!(result.is_ready(), authenticated);
            assert_eq!(
                result.method,
                judgement::VerificationMethod::AuthenticatedDiscovery
            );
        }
    }

    #[test]
    fn fake_provider_returns_typed_answers_for_all_supported_kinds() {
        let context = bcode_model::ProviderRequestContext {
            auth: Some(bcode_model::ProviderAuthContext::default()),
            ..Default::default()
        };
        let listing = listing();
        let request = judgement::Request {
            model_id: "fake-judgement".into(),
            state: judgement::State::Text("sample".into()),
            questions: BTreeMap::from([
                (
                    "choice".into(),
                    Question::Choice {
                        instructions: "Pick".into(),
                        options: BTreeMap::from([
                            ("a".into(), "A".into()),
                            ("b".into(), "B".into()),
                        ]),
                    },
                ),
                (
                    "score".into(),
                    Question::Score {
                        instructions: "Rate".into(),
                        levels: vec!["bad".into(), "good".into()],
                    },
                ),
                (
                    "yes".into(),
                    Question::YesNo {
                        instructions: "True?".into(),
                    },
                ),
            ]),
        };
        let response = judge(&ProviderRequest {
            judgement: request.clone(),
            provider_context: context,
        })
        .unwrap();
        judgement::validate_response(
            &request,
            judgement::select_supported_model(&request, &listing).unwrap(),
            &response,
        )
        .unwrap();
        assert!(matches!(
            response.answers["yes"],
            Answer::YesNo { probability: 0.75 }
        ));
    }
}
