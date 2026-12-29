//! Gemini Decisions accepts typed input parts and answers keyed by question name.
use serde_json::{Map, Value, json};

use crate::models::{
    ModelError,
    decider::{Criteria, MATCH_LEVELS, candidate_id, questions},
    motor::vision::Http,
};

pub(in crate::models) async fn send(
    http: &Http,
    mut state: Value,
    images: Vec<String>,
) -> Result<Value, ModelError> {
    let mut named = Map::new();
    for question in questions(&mut state)? {
        let mut item = match question.criteria {
            Criteria::Predicate => json!({"type":"noul"}),
            Criteria::Choice(options) => {
                let criteria: Map<_, _> = options
                    .iter()
                    .enumerate()
                    .map(|(index, label)| (candidate_id(index), label.clone()))
                    .collect();
                json!({"type":"choice","criteria":criteria})
            }
            Criteria::Score => json!({"type":"score","criteria":MATCH_LEVELS}),
        };
        item["instructions"] = json!(question.instructions);
        named.insert(question.name.into(), item);
    }
    let mut input = vec![json!({"type":"text", "text": state.to_string()})];
    for image in images {
        let data = image
            .strip_prefix("data:image/png;base64,")
            .ok_or_else(|| ModelError::Protocol("Expected a PNG decision image".into()))?;
        input.push(json!({"type":"image","mime_type":"image/png","data":data}));
    }
    let mut body = json!({"model":http.model,"questions":named});
    body["input"] = Value::Array(input);
    let response = http.post("/v1beta/decisions", body).await?;
    validate(&named, &response["answers"])?;
    Ok(response)
}

fn unit(value: &Value) -> bool {
    value.as_f64().is_some_and(|p| (0.0..=1.0).contains(&p))
}

fn validate(questions: &Map<String, Value>, answers: &Value) -> Result<(), ModelError> {
    let invalid = || ModelError::Protocol("Invalid Gemini decision answers".into());
    let answers = answers
        .as_object()
        .filter(|a| a.len() == questions.len())
        .ok_or_else(invalid)?;
    for (name, question) in questions {
        let answer = answers.get(name).ok_or_else(invalid)?;
        if answer["type"] != question["type"] || answer.get("confidence").is_some_and(|p| !unit(p))
        {
            return Err(invalid());
        }
        match question["type"].as_str() {
            Some("noul") if unit(&answer["noul"]) => {}
            Some("choice") => {
                let criteria = question["criteria"].as_object().ok_or_else(invalid)?;
                let choice = answer["choice"]
                    .as_str()
                    .filter(|key| criteria.contains_key(*key))
                    .ok_or_else(invalid)?;
                if !unit(&answer["confidence"]) {
                    return Err(invalid());
                }
                if let Some(values) = answer.get("probabilities") {
                    let values = values.as_object().ok_or_else(invalid)?;
                    if values.len() != criteria.len()
                        || !criteria.keys().all(|key| values.get(key).is_some_and(unit))
                        || values
                            .values()
                            .any(|p| p.as_f64() > values[choice].as_f64())
                    {
                        return Err(invalid());
                    }
                }
            }
            // A singleton has two levels, so the score is the probability of level one.
            // The service may round the two fields separately to hundredths.
            Some("score") if unit(&answer["score"]) => {
                if let Some(legend) = answer.get("legend")
                    && legend != &json!({"0":MATCH_LEVELS[0],"1":MATCH_LEVELS[1]})
                {
                    return Err(invalid());
                }
                if let Some(values) = answer.get("probabilities")
                    && (values
                        .as_object()
                        .is_none_or(|map| map.len() != MATCH_LEVELS.len())
                        || !unit(&values["0"])
                        || !unit(&values["1"])
                        || (values["1"].as_f64().unwrap() - answer["score"].as_f64().unwrap())
                            .abs()
                            > 0.01)
                {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_mistyped_and_out_of_range_answers() {
        let questions = json!({
            "review":{"type":"noul"},
            "match":{"type":"score","criteria":MATCH_LEVELS},
            "pick":{"type":"choice","criteria":{"a":"left","b":"right"}}
        });
        let questions = questions.as_object().unwrap();
        let valid = json!({
            "review":{"type":"noul","noul":0.1},
            "match":{"type":"score","score":0.4},
            "pick":{"type":"choice","choice":"a","confidence":0.9}
        });
        validate(questions, &valid).unwrap();
        for (name, bad) in [
            ("review", json!({"type":"noul","noul":2})),
            ("review", json!({"type":"noul","noul":false})),
            ("match", json!({"type":"choice","score":1})),
            ("match", json!({"type":"score","score":-0.1})),
            (
                "match",
                json!({"type":"score","score":0.9,"probabilities":{"0":1,"1":0}}),
            ),
            (
                "match",
                json!({"type":"score","score":0.9,"probabilities":{"0":1}}),
            ),
            ("pick", json!({"type":"choice","choice":"c","confidence":1})),
            (
                "pick",
                json!({"type":"choice","choice":"a","confidence":1.5}),
            ),
            (
                "pick",
                json!({"type":"choice","choice":"a","confidence":1,"probabilities":{"a":0,"b":1}}),
            ),
        ] {
            let mut answers = valid.clone();
            answers[name] = bad;
            assert!(matches!(
                validate(questions, &answers),
                Err(ModelError::Protocol(_))
            ));
            answers.as_object_mut().unwrap().remove(name);
            assert!(validate(questions, &answers).is_err());
        }
    }
}
