//! AWS persistence backend (S3 for bundles, DynamoDB for results/metadata).
//!
//! Implements SurveyPersistenceClient by storing survey bundles as files on s3 and their metadata/results in a dynamodb table.
//! Using this module expects the application to run in an environment with existing aws setup. It draws AWS region and credentials according to aws-config crate behavior.
//! Resources are not created by this module. It expects an existing bucket and table, configured with correct permissions.

use crate::shared::persistence::models::{Answer, HighscoreEntry, QuestionAnswer, QuestionType, SurveyResult, SurveySummary};
use crate::shared::persistence::{PersistenceError, SurveyPersistenceClient, has_conditionals, read_survey_config_from_zip};
use aws_sdk_dynamodb::types::AttributeValue as Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use survey_tool_cli::SurveyType;
use survey_tool_cli::{SurveyConfig, SurveyContentType};
use uuid::Uuid;

/// Build an aws persistence client.
///
/// Validates that the bucket and table exist and are accessible.
pub async fn new(
    bucket: &str,
    bucket_prefix: &str,
    survey_dynamo_table: &str,
    result_dynamo_table: &str,
    highscore_dynamo_index: &str,
) -> Result<Arc<dyn SurveyPersistenceClient>, PersistenceError> {
    let config = aws_config::load_from_env().await;
    let test_key = Uuid::new_v4().to_string();

    //setup s3 and check bucket access
    let s3 = aws_sdk_s3::Client::new(&config);
    let key = PathBuf::from_str(bucket_prefix).map_err(|e| PersistenceError::ConfigError(e.to_string()))?.with_file_name(test_key).with_extension("test");
    let content = "startup check".as_bytes();
    let body = aws_sdk_s3::primitives::ByteStream::from_static(content);
    s3.put_object().bucket(bucket).key(key.to_str().unwrap()).body(body).send().await.map_err(s3_err)?;
    let obj = s3.get_object().bucket(bucket).key(key.to_str().unwrap()).send().await.map_err(s3_err)?;
    assert_eq!(content, obj.body.bytes().unwrap(), "Retrieved object content is same as put before");
    s3.delete_object().bucket(bucket).key(key.to_str().unwrap()).send().await.map_err(s3_err)?;

    //setup dynamo
    let ddb = aws_sdk_dynamodb::Client::new(&config);
    //check survey tables
    ddb.query().table_name(survey_dynamo_table).select(aws_sdk_dynamodb::types::Select::Count).send().await.map_err(ddb_err)?;
    ddb.query().table_name(result_dynamo_table).select(aws_sdk_dynamodb::types::Select::Count).send().await.map_err(ddb_err)?;
    //check highscore index
    ddb.query()
        .table_name(result_dynamo_table)
        .index_name(highscore_dynamo_index)
        .select(aws_sdk_dynamodb::types::Select::Count)
        .send()
        .await
        .map_err(ddb_err)?;

    Ok(Arc::new(AWSSurveyPersistenceClient {
        s3_bucket: bucket.to_string(),
        s3_bucket_prefix: bucket_prefix.to_string(),
        s3_client: s3,
        survey_table: survey_dynamo_table.to_string(),
        result_table: result_dynamo_table.to_string(),
        highscore_index: highscore_dynamo_index.to_string(),
        dynamo_db_client: ddb,
    }))
}

/// AWS [`SurveyPersistenceClient`]: bundle files into an S3 bucket, metadata in dynamo db.
#[derive(Debug)]
pub struct AWSSurveyPersistenceClient {
    s3_bucket: String,
    s3_bucket_prefix: String,
    s3_client: aws_sdk_s3::Client,

    survey_table: String,
    result_table: String,
    highscore_index: String,
    dynamo_db_client: aws_sdk_dynamodb::Client,
}

impl AWSSurveyPersistenceClient {
    //this is a convenient method using path building. however probably won't work on windows due to slash vs. backslash
    fn s3_key(&self, id: &str) -> String {
        Path::new(&self.s3_bucket_prefix).join(id).with_extension("zip").to_str().expect("valid utf-8 id").to_string()
    }
}

// --- Table structure
// survey table:
// - [PK] surveyID: string
// - name: string
// - desc: string
// - type: string
// - active: bool
// - pages_count: number
// - question_count: number
// - conditionals: bool
// - submit_count: number
// - first_submit_time: string | null
// - last_submit_time: string | null
// - min_score: number | null
// - max_score: number | null
// - sum_score: number | null

// result table:
// - [PK] surveyID: string
// - [SK] resultID: string
// - origin: string
// - start_time: string
// - end_time: string
// - answered_pages: number
// - answered_questions: number
// - user: string | null
// - score: number | null
// - answers: List
//      - question_id: number
//        question_title: string
//        question_type: string
//        answered: bool
//        answer: number | string | map | list | null

// highscore global secondary index:
// - [PK] surveyID: string
// - [SK] score: number
// - user: string
// - end_time: string
// (- resultID: string)

const S3_META_SURVEY_TITLE: &str = "survey_title";
const DYNAMO_SURVEY_PK: &str = "surveyID";
const DYNAMO_RESULT_PK: &str = "surveyID";
const DYNAMO_RESULT_SK: &str = "resultID";
const DYNAMO_HIGHSCORE_INDEX_PK: &str = "surveyID";

#[tonic::async_trait]
impl SurveyPersistenceClient for AWSSurveyPersistenceClient {
    async fn save_survey(&self, survey: Vec<u8>) -> Result<String, PersistenceError> {
        let survey_id = Uuid::new_v4().to_string();

        // extract survey information
        let config = read_survey_config_from_zip(&survey).await?;

        // save file to storage
        let content = aws_sdk_s3::primitives::ByteStream::from(survey);
        self.s3_client
            .put_object()
            .bucket(&self.s3_bucket)
            .key(self.s3_key(&survey_id))
            .metadata(S3_META_SURVEY_TITLE, &config.title)
            .body(content)
            .send()
            .await
            .map_err(s3_err)?;

        // insert survey into database
        self.dynamo_db_client
            .put_item()
            .table_name(&self.survey_table)
            .set_item(Some(survey_summary_from_config(&config, &survey_id).into()))
            .send()
            .await
            .map_err(ddb_err)?;

        Ok(survey_id)
    }

    async fn get_survey(&self, id: &str) -> Result<Vec<u8>, PersistenceError> {
        let survey = self.s3_client.get_object().bucket(&self.s3_bucket).key(self.s3_key(id)).send().await.map_err(s3_err)?;
        Ok(survey.body.collect().await.map_err(|e| PersistenceError::StorageError(e.to_string()))?.to_vec())
    }

    async fn get_survey_summary(&self, id: &str) -> Result<SurveySummary, PersistenceError> {
        let result =
            self.dynamo_db_client.get_item().table_name(&self.survey_table).key(DYNAMO_SURVEY_PK, Value::S(id.into())).send().await.map_err(ddb_err)?;
        Ok(result.item.ok_or(PersistenceError::NotFound(format!("{id} not found")))?.try_into()?)
    }

    async fn survey_exist(&self, id: &str) -> Result<bool, PersistenceError> {
        // check table
        let out = self
            .dynamo_db_client
            .get_item()
            .table_name(&self.survey_table)
            .key(DYNAMO_SURVEY_PK, Value::S(id.into()))
            .projection_expression(DYNAMO_SURVEY_PK)
            .send()
            .await
            .map_err(ddb_err)?;
        if out.item.is_none() {
            return Ok(false);
        }

        // check s3
        match self.s3_client.head_object().bucket(&self.s3_bucket).key(self.s3_key(id)).send().await {
            Ok(_) => (),
            Err(aws_sdk_s3::error::SdkError::ServiceError(e)) if e.err().is_not_found() => return Ok(false),
            Err(e) => return Err(s3_err(e)),
        }

        Ok(true)
    }

    async fn list_surveys(&self, active: Option<bool>, survey_type: Option<SurveyType>) -> Result<Vec<SurveySummary>, PersistenceError> {
        let filter = match (active, survey_type) {
            (None, None) => None,
            (Some(_), None) => Some("active = :active".to_string()),
            (None, Some(_)) => Some("type = :type".to_string()),
            (Some(_), Some(_)) => Some("active = :active AND type = :type".to_string()),
        };
        let mut attribute_values = HashMap::with_capacity(2);
        if let Some(active) = active {
            attribute_values.insert(":active".to_string(), Value::Bool(active));
        };
        if let Some(survey_type) = survey_type {
            attribute_values.insert(":type".to_string(), Value::S(survey_type.to_string()));
        };

        let scan = self
            .dynamo_db_client
            .scan()
            .table_name(&self.survey_table)
            .set_filter_expression(filter)
            .set_expression_attribute_values(Some(attribute_values))
            .into_paginator()
            .items()
            .send()
            .collect::<Result<Vec<_>, _>>()
            .await
            .map_err(ddb_err)?;

        Ok(scan.into_iter().map(SurveySummary::try_from).collect::<Result<Vec<_>, _>>()?)
    }

    async fn delete_survey(&self, id: &str) -> Result<(), PersistenceError> {
        // delete from tables
        self.delete_results(id).await?;
        self.dynamo_db_client.delete_item().table_name(&self.survey_table).key(DYNAMO_SURVEY_PK, Value::S(id.into())).send().await.map_err(ddb_err)?;

        // delete from s3
        self.s3_client.delete_object().bucket(&self.s3_bucket).key(self.s3_key(id)).send().await.map_err(s3_err)?;

        Ok(())
    }

    async fn set_survey_state(&self, id: &str, active: bool) -> Result<(), PersistenceError> {
        match self
            .dynamo_db_client
            .update_item()
            .table_name(&self.survey_table)
            .key(DYNAMO_SURVEY_PK, Value::S(id.into()))
            .update_expression("SET active = :state")
            .expression_attribute_values(":state", Value::Bool(active))
            .condition_expression(format!("attribute_exists({DYNAMO_SURVEY_PK})")) //update item also inserts non-existing items, hence this condition
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(e)
                if let Some(err) = e.as_service_error()
                    && err.is_conditional_check_failed_exception() =>
            {
                Err(PersistenceError::NotFound(format!("{id} not found")))
            },
            Err(e) => Err(PersistenceError::DbError(e.to_string())),
        }
    }

    async fn get_survey_active(&self, id: &str) -> Result<bool, PersistenceError> {
        let item = self
            .dynamo_db_client
            .get_item()
            .table_name(&self.survey_table)
            .key(DYNAMO_SURVEY_PK, Value::S(id.into()))
            .projection_expression("active")
            .send()
            .await
            .map_err(ddb_err)?;

        match item.item {
            None => Err(PersistenceError::NotFound(format!("{id} not found"))),
            Some(i) => {
                let val = i.get("active").ok_or(PersistenceError::DbError("active attribute not available".to_string()))?;
                Ok(*val.as_bool().map_err(|e| PersistenceError::DbError(format!("active attribute not a bool ({e:?})")))?)
            },
        }
    }

    async fn save_result(&self, id: &str, result: SurveyResult) -> Result<(), PersistenceError> {
        // the 3 dynamo db updates should ideally be safeguarded (e.g. transaction)

        let score = result.score;
        let submit_time = result.end_time.clone();

        // --- save result
        let result_id = Uuid::new_v4().to_string();
        let mut item: HashMap<String, Value> = result_item_from_survey_result(id, &result_id, result);
        item.insert(DYNAMO_RESULT_PK.into(), Value::S(id.into()));
        item.insert(DYNAMO_RESULT_SK.into(), Value::S(result_id));

        self.dynamo_db_client.put_item().table_name(&self.result_table).set_item(Some(item)).send().await.map_err(ddb_err)?;

        // --- update summary
        // update submit and score sum
        let update_expression = if score.is_some() { "ADD submit_count 1, sum_score :score" } else { "ADD submit_count 1" };
        let result = match self
            .dynamo_db_client
            .update_item()
            .table_name(&self.survey_table)
            .key(DYNAMO_SURVEY_PK, Value::S(id.into()))
            .update_expression(update_expression)
            .expression_attribute_values(":score", Value::N(score.unwrap_or_default().to_string()))
            .condition_expression(format!("attribute_exists({DYNAMO_SURVEY_PK})")) //update item also inserts non-existing items, hence this condition
            .return_values(aws_sdk_dynamodb::types::ReturnValue::AllNew)
            .send()
            .await
        {
            Ok(i) => i.attributes.unwrap(),
            Err(e)
                if let Some(err) = e.as_service_error()
                    && err.is_conditional_check_failed_exception() =>
            {
                return Err(PersistenceError::NotFound(format!("{id} not found")));
            },
            Err(e) => return Err(ddb_err(e)),
        };

        //check min, max, first and last
        let mut update_expression = Vec::new();
        match result.get("min_score") {
            None if score.is_some() => update_expression.push("min_score = :score"),
            Some(s)
                if score.is_some()
                    && let Some(i) = value_as_number::<i32>(s)
                    && i > score.unwrap() =>
            {
                update_expression.push("min_score = :score")
            },
            _ => (),
        }
        match result.get("max_score") {
            None if score.is_some() => update_expression.push("max_score = :score"),
            Some(s)
                if score.is_some()
                    && let Some(i) = value_as_number::<i32>(s)
                    && i < score.unwrap() =>
            {
                update_expression.push("max_score = :score")
            },
            _ => (),
        }
        match result.get("first_submit_time") {
            None => update_expression.push("first_submit_time = :submit_time"),
            Some(s)
                if let Some(s) = value_as_string(s)
                    && s > submit_time =>
            {
                update_expression.push("first_submit_time = :submit_time")
            },
            _ => (),
        }
        match result.get("last_submit_time") {
            None => update_expression.push("last_submit_time = :submit_time"),
            Some(s)
                if let Some(s) = value_as_string(s)
                    && s < submit_time =>
            {
                update_expression.push("last_submit_time = :submit_time")
            },
            _ => (),
        }

        if update_expression.is_empty() {
            return Ok(());
        }

        let update_expression = format!("SET {}", update_expression.join(", "));
        self.dynamo_db_client
            .update_item()
            .table_name(&self.survey_table)
            .key(DYNAMO_SURVEY_PK, Value::S(id.into()))
            .update_expression(update_expression)
            .expression_attribute_values(":score", Value::N(score.unwrap_or_default().to_string()))
            .expression_attribute_values(":submit_time", Value::S(submit_time))
            .send()
            .await
            .map_err(ddb_err)?;

        Ok(())
    }

    async fn get_results(&self, id: &str) -> Result<Vec<SurveyResult>, PersistenceError> {
        let results = self
            .dynamo_db_client
            .query()
            .table_name(&self.result_table)
            .key_condition_expression("#pk = :id")
            .expression_attribute_names("#pk", DYNAMO_RESULT_PK)
            .expression_attribute_values(":id", Value::S(id.into()))
            .into_paginator()
            .items()
            .send()
            .collect::<Result<Vec<_>, _>>()
            .await
            .map_err(ddb_err)?;

        Ok(results.into_iter().map(SurveyResult::try_from).collect::<Result<Vec<_>, _>>()?)
    }

    async fn delete_results(&self, id: &str) -> Result<(), PersistenceError> {
        // we cant delete based on partition key only, hence we need to query for all results with pk and sk first
        let result_entries = self
            .dynamo_db_client
            .query()
            .table_name(&self.result_table)
            .key_condition_expression("#pk = :id")
            .expression_attribute_names("#pk", DYNAMO_RESULT_PK)
            .expression_attribute_values(":id", Value::S(id.into()))
            .projection_expression(format!("{}, {}", DYNAMO_RESULT_PK, DYNAMO_RESULT_SK))
            .send()
            .await
            .map_err(ddb_err)?;

        for chunk in result_entries.items.unwrap_or_default().chunks(25) {
            let output = self
                .dynamo_db_client
                .batch_write_item()
                .request_items(
                    &self.result_table,
                    chunk
                        .iter()
                        .map(|item| {
                            let delete = aws_sdk_dynamodb::types::DeleteRequest::builder().set_key(Some(item.to_owned())).build().unwrap();
                            aws_sdk_dynamodb::types::WriteRequest::builder().delete_request(delete).build()
                        })
                        .collect(),
                )
                .send()
                .await
                .map_err(ddb_err)?;

            let mut unprocessed = output.unprocessed_items.unwrap_or_default();
            while !unprocessed.is_empty() {
                let output = self.dynamo_db_client.batch_write_item().set_request_items(Some(unprocessed)).send().await.map_err(ddb_err)?;
                unprocessed = output.unprocessed_items.unwrap_or_default();
            }
        }

        Ok(())
    }

    async fn get_highscore(&self, id: &str, limit: u32) -> Result<Vec<HighscoreEntry>, PersistenceError> {
        let results = self
            .dynamo_db_client
            .query()
            .table_name(&self.result_table)
            .index_name(&self.highscore_index)
            .limit(limit as i32)
            .key_condition_expression("#pk = :id")
            .expression_attribute_names("#pk", DYNAMO_HIGHSCORE_INDEX_PK)
            .expression_attribute_values(":id", Value::S(id.into()))
            .scan_index_forward(false)
            .send()
            .await
            .map_err(ddb_err)?;

        Ok(results.items.unwrap_or_default().into_iter().map(|item| item.try_into()).collect::<Result<Vec<_>, _>>()?)
    }
}

// only used on initial survey creation. Not taking care of avg score!
impl From<SurveySummary> for HashMap<String, Value> {
    fn from(value: SurveySummary) -> Self {
        let mut item = HashMap::new();

        item.insert("surveyID".to_string(), Value::S(value.id));
        item.insert("name".to_string(), Value::S(value.title));
        item.insert("desc".to_string(), Value::S(value.description));
        item.insert("type".to_string(), Value::S(value.survey_type.to_string()));
        item.insert("active".to_string(), Value::Bool(value.active));
        item.insert("pages_count".to_string(), Value::N(value.page_count.to_string()));
        item.insert("question_count".to_string(), Value::N(value.question_count.to_string()));
        item.insert("conditionals".to_string(), Value::Bool(value.conditionals));
        item.insert("submit_count".to_string(), Value::N(value.submit_count.to_string()));
        if let Some(t) = value.first_submit_time {
            item.insert("first_submit_time".to_string(), Value::S(t));
        }
        if let Some(t) = value.last_submit_time {
            item.insert("last_submit_time".to_string(), Value::S(t));
        }
        if let Some(s) = value.min_score {
            item.insert("min_score".to_string(), Value::N(s.to_string()));
        }
        if let Some(s) = value.max_score {
            item.insert("max_score".to_string(), Value::N(s.to_string()));
        }

        item
    }
}

impl TryFrom<HashMap<String, Value>> for SurveySummary {
    type Error = PersistenceError;

    fn try_from(value: HashMap<String, Value>) -> Result<Self, Self::Error> {
        let survey_type = match attr_as_string("type", &value)?.as_ref() {
            "quiz" => SurveyType::Quiz,
            _ => SurveyType::Survey,
        };
        let submit_count = attr_as_number("submit_count", &value)?;

        let first_submit_time = optionize(attr_as_string("first_submit_time", &value))?;
        let last_submit_time = optionize(attr_as_string("last_submit_time", &value))?;
        let min_score = optionize(attr_as_number("min_score", &value))?;
        let max_score = optionize(attr_as_number("max_score", &value))?;
        let sum_score: Option<u32> = optionize(attr_as_number("sum_score", &value))?;
        let avg_score = if submit_count == 0 || sum_score.is_none() { None } else { Some(sum_score.unwrap_or_default() as f32 / submit_count as f32) };

        Ok(SurveySummary {
            id: attr_as_string("surveyID", &value)?,
            title: attr_as_string("name", &value)?,
            description: attr_as_string("desc", &value)?,
            survey_type,
            active: attr_as_bool("active", &value)?,
            page_count: attr_as_number("pages_count", &value)?,
            question_count: attr_as_number("question_count", &value)?,
            submit_count,
            conditionals: attr_as_bool("conditionals", &value)?,
            first_submit_time,
            last_submit_time,
            min_score,
            max_score,
            avg_score,
        })
    }
}

// create SurveySummary from a SurveyConfig, filling in missing values with defaults
fn survey_summary_from_config(config: &SurveyConfig, id: &str) -> SurveySummary {
    SurveySummary {
        id: id.to_string(),
        title: config.title.clone(),
        description: config.description.clone(),
        survey_type: config.survey_type,
        active: true,
        page_count: config.pages.len() as u32,
        question_count: config.pages.iter().map(|p| p.content.len() as u32).sum(),
        submit_count: 0,
        conditionals: has_conditionals(config),
        first_submit_time: None,
        last_submit_time: None,
        min_score: None,
        max_score: None,
        avg_score: None,
    }
}

fn result_item_from_survey_result(survey_id: &str, result_id: &str, result: SurveyResult) -> HashMap<String, Value> {
    let mut item = HashMap::new();

    item.insert("surveyID".to_string(), Value::S(survey_id.to_string()));
    item.insert("resultID".to_string(), Value::S(result_id.to_string()));
    item.insert("origin".to_string(), Value::S(result.origin));
    item.insert("start_time".to_string(), Value::S(result.start_time));
    item.insert("end_time".to_string(), Value::S(result.end_time));
    item.insert("answered_pages".to_string(), Value::N(result.answered_pages.to_string()));
    item.insert("answered_questions".to_string(), Value::N(result.answered_questions.to_string()));
    if let Some(u) = result.user {
        item.insert("user".to_string(), Value::S(u));
    }
    if let Some(s) = result.score {
        item.insert("score".to_string(), Value::N(s.to_string()));
    }
    let answers = result.answers.into_iter().map(map_answer_to_value).collect();
    item.insert("answers".to_string(), Value::L(answers));

    item
}

fn map_answer_to_value(answer: QuestionAnswer) -> Value {
    let mut map = HashMap::new();

    map.insert("question_id".to_string(), Value::N(answer.question_id.to_string()));
    map.insert("question_title".to_string(), Value::S(answer.question_title));
    map.insert("question_type".to_string(), Value::S(answer.question_type.to_string()));
    map.insert("answered".to_string(), Value::Bool(answer.is_answered));

    if let Some(a) = answer.answer {
        let val = match a {
            Answer::Data(d) => Value::S(d),
            Answer::Choice(c) => Value::L(c.into_iter().map(Value::S).collect()),
            Answer::Text(t) => Value::S(t),
            Answer::Rating(r) => Value::N(r.to_string()),
            Answer::Likert(l) => Value::M(l.into_iter().map(|(k, v)| (k, Value::S(v))).collect()),
            Answer::Datetime(dt) => Value::S(dt),
            Answer::Slider(v1, v2) => {
                let mut vec = Vec::with_capacity(2);
                vec.push(Value::N(v1.to_string()));
                if let Some(v) = v2 {
                    vec.push(Value::N(v.to_string()));
                }
                Value::L(vec)
            },
        };
        map.insert("answer".to_string(), val);
    }

    Value::M(map)
}

impl TryFrom<HashMap<String, Value>> for HighscoreEntry {
    type Error = PersistenceError;

    fn try_from(value: HashMap<String, Value>) -> Result<Self, Self::Error> {
        Ok(HighscoreEntry { name: attr_as_string("user", &value)?, score: attr_as_number("score", &value)?, time: attr_as_string("end_time", &value)? })
    }
}

impl TryFrom<HashMap<String, Value>> for SurveyResult {
    type Error = PersistenceError;

    fn try_from(value: HashMap<String, Value>) -> Result<Self, Self::Error> {
        let user = optionize(attr_as_string("user", &value))?;
        let score = optionize(attr_as_number("score", &value))?;

        let Some(answers) = value.get("answers") else { return Err(PersistenceError::NotFound("no answers in result".to_string())) };
        let Ok(answers) = answers.as_l() else { return Err(PersistenceError::SchemaError("answers attribute is no list".to_string())) };
        let answers = answers.into_iter().map(map_value_to_answer).collect::<Result<Vec<_>, _>>()?;

        Ok(SurveyResult {
            origin: attr_as_string("origin", &value)?,
            start_time: attr_as_string("start_time", &value)?,
            end_time: attr_as_string("end_time", &value)?,
            user,
            score,
            answered_pages: attr_as_number("answered_pages", &value)?,
            answered_questions: attr_as_number("answered_questions", &value)?,
            answers,
        })
    }
}

fn map_value_to_answer(answer: &Value) -> Result<QuestionAnswer, PersistenceError> {
    let map = answer.as_m().or(Err(PersistenceError::SchemaError("answer list not a map".to_string())))?;

    let question_type =
        QuestionType::from_str(&attr_as_string("question_type", map)?).or(Err(PersistenceError::SchemaError("cant parse question_type".to_string())))?;

    let answer = if let Some(value) = map.get("answer") {
        Some(match question_type {
            SurveyContentType::Text => Answer::Text(value_as_string(value).ok_or(PersistenceError::SchemaError("text answer not of type string".to_string()))?),
            SurveyContentType::Choice => {
                let choices = value.as_l().or(Err(PersistenceError::SchemaError("choice answer not a list".to_string())))?;
                Answer::Choice(
                    choices
                        .into_iter()
                        .map(|item| value_as_string(item).ok_or(PersistenceError::SchemaError("text answer not of type text".to_string())))
                        .collect::<Result<Vec<_>, _>>()?,
                )
            },
            SurveyContentType::Data => Answer::Data(value_as_string(value).ok_or(PersistenceError::SchemaError("data answer not of type string".to_string()))?),
            SurveyContentType::Rating => {
                Answer::Rating(value_as_number(value).ok_or(PersistenceError::SchemaError("rating answer not of type number".to_string()))?)
            },
            SurveyContentType::Likert => {
                let likert = value.as_m().or(Err(PersistenceError::SchemaError("likert answer not a map".to_string())))?;
                Answer::Likert(
                    likert
                        .iter()
                        .map(|(k, v)| {
                            value_as_string(v).map(|v| (k.to_string(), v)).ok_or(PersistenceError::SchemaError("text answer not of type text".to_string()))
                        })
                        .collect::<Result<HashMap<_, _>, _>>()?,
                )
            },
            SurveyContentType::DateTime => {
                Answer::Datetime(value_as_string(value).ok_or(PersistenceError::SchemaError("datetime answer not of type string".to_string()))?)
            },
            SurveyContentType::Slider => {
                let l = value.as_l().or(Err(PersistenceError::SchemaError("slider answer not a list".to_string())))?;
                let first = value_as_number(l.first().ok_or(PersistenceError::SchemaError("slider answer list is empty".to_string()))?)
                    .ok_or(PersistenceError::SchemaError("slider list elements not of type number".to_string()))?;
                let second = if let Some(s) = l.get(1) {
                    Some(value_as_number(s).ok_or(PersistenceError::SchemaError("slider list elements not of type number".to_string()))?)
                } else {
                    None
                };
                Answer::Slider(first, second)
            },
            _ => return Err(PersistenceError::SchemaError(format!("unknown question_type: {question_type}"))),
        })
    } else {
        None
    };

    Ok(QuestionAnswer {
        question_id: attr_as_number("question_id", map)?,
        question_title: attr_as_string("question_title", map)?,
        question_type,
        is_answered: attr_as_bool("answered", map)?,
        answer,
    })
}

fn optionize<T>(result: Result<T, PersistenceError>) -> Result<Option<T>, PersistenceError> {
    match result {
        Ok(r) => Ok(Some(r)),
        Err(PersistenceError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

//the fact aws sdk is not providing helpers is ridiculous
fn attr_as_string(attr_name: &str, map: &HashMap<String, Value>) -> Result<String, PersistenceError> {
    let Some(v) = map.get(attr_name) else { return Err(PersistenceError::NotFound(format!("{attr_name} not found in map"))) };
    value_as_string(v).ok_or(PersistenceError::SchemaError(format!("{attr_name} attribute")))
}

fn value_as_string(val: &Value) -> Option<String> {
    if let Ok(s) = val.as_s() { Some(s.to_owned()) } else { None }
}

fn attr_as_number<N: FromStr>(attr_name: &str, map: &HashMap<String, Value>) -> Result<N, PersistenceError> {
    let Some(v) = map.get(attr_name) else { return Err(PersistenceError::NotFound(format!("{attr_name} not found in map"))) };
    value_as_number(v).ok_or(PersistenceError::SchemaError(format!("{attr_name} attribute")))
}

fn value_as_number<N: FromStr>(val: &Value) -> Option<N> {
    if let Ok(s) = val.as_n()
        && let Ok(i) = s.parse::<N>()
    {
        Some(i)
    } else {
        None
    }
}

fn attr_as_bool(attr_name: &str, map: &HashMap<String, Value>) -> Result<bool, PersistenceError> {
    let Some(v) = map.get(attr_name) else { return Err(PersistenceError::NotFound(format!("{attr_name} not found in map"))) };
    if let Ok(b) = v.as_bool() { Ok(*b) } else { Err(PersistenceError::SchemaError(format!("{attr_name} attribute"))) }
}

fn s3_err<T>(error: aws_sdk_s3::error::SdkError<T>) -> PersistenceError
where
    aws_sdk_s3::Error: From<aws_sdk_s3::error::SdkError<T>>,
{
    let err: aws_sdk_s3::Error = error.into();
    match err {
        aws_sdk_s3::Error::AccessDenied(e) => PersistenceError::StorageAccessError(e.to_string()),
        aws_sdk_s3::Error::InvalidRequest(e) => PersistenceError::StorageError(e.to_string()),
        aws_sdk_s3::Error::NoSuchAnnotation(e) => PersistenceError::StorageError(e.to_string()),
        aws_sdk_s3::Error::NoSuchBucket(e) => PersistenceError::NotFound(e.to_string()),
        aws_sdk_s3::Error::NoSuchKey(e) => PersistenceError::NotFound(e.to_string()),
        aws_sdk_s3::Error::NoSuchUpload(e) => PersistenceError::StorageError(e.to_string()),
        aws_sdk_s3::Error::NotFound(e) => PersistenceError::NotFound(e.to_string()),
        aws_sdk_s3::Error::TooManyParts(e) => PersistenceError::StorageError(e.to_string()),
        _ => PersistenceError::StorageError(format!("S3 error: {}", err)),
    }
}

fn ddb_err<T>(error: aws_sdk_dynamodb::error::SdkError<T>) -> PersistenceError
where
    aws_sdk_dynamodb::Error: From<aws_sdk_dynamodb::error::SdkError<T>>,
{
    let err: aws_sdk_dynamodb::Error = error.into();
    match err {
        aws_sdk_dynamodb::Error::DuplicateItemException(_) => PersistenceError::DbError(format!("DynamoDB key duplication: {}", err)),
        aws_sdk_dynamodb::Error::ResourceNotFoundException(_) => PersistenceError::DbError(format!("DynamoDB resource not found: {}", err)),
        aws_sdk_dynamodb::Error::TableNotFoundException(_) => PersistenceError::DbError(format!("DynamoDB table not found: {}", err)),
        aws_sdk_dynamodb::Error::ThrottlingException(_) => PersistenceError::DbError(format!("DynamoDB throttling: {}", err)),
        _ => PersistenceError::DbError(format!("DynamoDB error: {}", err)),
    }
}
