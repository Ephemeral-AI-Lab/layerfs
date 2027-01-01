//! What a session's check brings along in its message, so that one round trip
//! answers both. The reply to a read waits on the connection for the call,
//! which asks for the statement as it always did and finds it answered. The
//! check alone says whether the session serves; how long the read takes
//! decides nothing, and it is waited for on the session that sent it. Its
//! reply is as old as the check, so it answers that one call: any other use
//! of the connection forgets it.
//!
//! A held session (`PostgresStorage::current`) sends the first read of its
//! next call, if this connection has prepared it ([`First`]). A new session
//! has prepared nothing: its open's check also prepares what the call it
//! opens for sends, and runs the call's first read once with its types given
//! ([`Ahead`]).
use super::{
    connection::State,
    driver::{Driver, Error},
    pipeline::{self, Reply},
    prepare, rows,
};
use crate::backend::{error::BackendError, postgresql::history::statements, seam::Param};
use crate::history::graph::{branch::context_statement, layerstack::named_statement};
use layerfs_history::{ContextTarget, HistoryName};
use postgres::{
    types::{ToSql, Type},
    Row, SimpleQueryMessage, Statement,
};

/// What a call reads first, which a session's check brings along.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FirstRead {
    /// A project's history context (`HistoryCatalog::read_context`).
    Context(HistoryName, ContextTarget),
    /// A project by its name (`HistoryCatalog::layer_stack_named`).
    Project(HistoryName),
}

impl FirstRead {
    /// The history statement it sends, and its parameters.
    pub(crate) fn statement(&self) -> (&'static str, Vec<Param>) {
        match self {
            Self::Context(project, target) => context_statement(project, target),
            Self::Project(name) => named_statement(name),
        }
    }
}

/// One read statement to send with a check.
pub(crate) struct First {
    text: String,
    params: Vec<Param>,
    pub(super) statement: Statement,
}

impl First {
    /// Its parameters as the driver sends them.
    pub(super) fn values(&self) -> Option<Vec<rows::Bound>> {
        (self.params.iter().cloned().zip(self.statement.params()))
            .map(|(param, ty)| Some(rows::bind(param, ty).ok()?.0))
            .collect()
    }
}

/// The reply to a call's first read, until the call asks for it or for
/// anything else.
pub(crate) struct Answered {
    text: String,
    params: Vec<Param>,
    reply: Result<Reply, Error>,
}

/// What a new session sends in one message with its check.
#[derive(Default)]
pub(crate) struct Ahead {
    /// The statements to prepare. One the server refuses is prepared again
    /// where it is first used, and refused there.
    pub(crate) texts: Vec<String>,
    /// The first read of the call the session opens for, as an autocommit
    /// read sends it.
    pub(crate) first: Option<(String, Vec<Param>)>,
}

impl Ahead {
    /// The statements `texts` and nothing to run.
    pub(crate) fn prepares(texts: Vec<String>) -> Self {
        Self { texts, first: None }
    }

    /// History statement `key` with `params` as the first read, prepared for
    /// the session's later calls too.
    pub(crate) fn reading(mut self, schema: &str, (key, params): (&str, Vec<Param>)) -> Self {
        if let Some(text) = fenced(key, schema) {
            self.texts.push(text.clone());
            self.first = Some((text, params));
        }
        self
    }
}

/// History statement `key` as an autocommit read sends it.
fn fenced(key: &str, schema: &str) -> Option<String> {
    let text = statements::qualified(key)?.replace("{s}", schema);
    Some(prepare::fenced(&text, schema))
}

impl State {
    /// History statement `key` with `params` as an autocommit read sends
    /// it, if this connection has prepared it.
    pub(crate) fn first(&self, schema: &str, (key, params): (&str, Vec<Param>)) -> Option<First> {
        let text = fenced(key, schema)?;
        let statement = self.cached_statement(&text)?.clone();
        Some(First {
            text,
            params,
            statement,
        })
    }

    /// Sends `check`, the first statement of a new session, with `ahead` in
    /// the same message, and answers what the check returned. `begin` starts
    /// the read transaction the statements are prepared in, whose search
    /// path resolves the tables they name without the schema.
    pub(crate) fn opening(
        &mut self,
        check: &str,
        ahead: Ahead,
        begin: &str,
    ) -> Result<Vec<SimpleQueryMessage>, Error> {
        if ahead.texts.is_empty() {
            return self.client.simple_query(check);
        }
        let work = &mut self.work;
        work.prepares += ahead.texts.len() as u64;
        work.transactions += 1;
        work.commits += 1;
        let (messages, statements) =
            self.client
                .opening(check, &ahead.texts, begin, ahead.first)?;
        for (text, statement) in ahead.texts.into_iter().zip(statements) {
            if let Some(statement) = statement {
                self.insert_statement(text, statement);
            }
        }
        Ok(messages)
    }
}

impl Driver {
    /// One flight: `check`, then `begin`, a prepare for each of `texts` and
    /// `COMMIT`, then `first` with the types of its values given. Answers the
    /// check's messages and each statement the server prepared; the reply to
    /// `first` waits for [`Self::answered`].
    fn opening(
        &mut self,
        check: &str,
        texts: &[String],
        begin: &str,
        first: Option<(String, Vec<Param>)>,
    ) -> Result<(Vec<SimpleQueryMessage>, Vec<Option<Statement>>), Error> {
        enum Answer {
            Messages(Vec<SimpleQueryMessage>),
            Statement(Statement),
            Rows(Vec<Row>),
        }
        let Self::Ordinary(client) = self else {
            return Err(Error::Refused(BackendError::ReadOnly));
        };
        let typed = first.as_ref().map(|(_, params)| {
            let typed = params.iter().map(|param| {
                let ty = rows::type_of(param);
                Ok((rows::bind(param.clone(), &ty)?.0, ty))
            });
            typed.collect::<Result<Vec<_>, BackendError>>()
        });
        let typed = typed.transpose()?;
        let values: Vec<(&(dyn ToSql + Sync), Type)> = (typed.iter().flatten())
            .map(|(value, ty)| (value.as_ref(), ty.clone()))
            .collect();
        let c = &client.client;
        let messages = |sql| async move { c.simple_query(sql).await.map(Answer::Messages) };
        let mut pending: Vec<pipeline::Pending<'_, Answer>> =
            vec![Box::pin(messages(check)), Box::pin(messages(begin))];
        for text in texts {
            pending.push(Box::pin(async move {
                c.prepare(text).await.map(Answer::Statement)
            }));
        }
        pending.push(Box::pin(messages("COMMIT")));
        if let Some((text, _)) = &first {
            let values = &values;
            pending.push(Box::pin(async move {
                c.query_typed(text, values).await.map(Answer::Rows)
            }));
        }
        let (_, replies) = client.runtime.block_on(pipeline::in_order(pending));
        client.heard_from(&replies);
        let mut replies = replies.into_iter();
        let checked = match replies.next() {
            Some(Ok(Answer::Messages(messages))) => messages,
            Some(Err(error)) => return Err(error),
            _ => return Err(Error::Unsent),
        };
        let statements = replies.by_ref().skip(1).take(texts.len());
        let statements = statements
            .map(|reply| match reply {
                Ok(Answer::Statement(statement)) => Some(statement),
                _ => None,
            })
            .collect();
        let reply = replies.nth(1).map(|reply| match reply? {
            Answer::Rows(rows) => Ok(Reply::Rows(rows)),
            _ => Err(Error::Unsent),
        });
        let answered = first.zip(reply).map(|((text, params), reply)| Answered {
            text,
            params,
            reply,
        });
        client.answered.set(answered);
        Ok((checked, statements))
    }
}

impl Answered {
    pub(super) fn to(first: First, reply: Result<Reply, Error>) -> Self {
        Self {
            text: first.text,
            params: first.params,
            reply,
        }
    }

    /// Whether it answers `sql` with `params`.
    pub(super) fn is(&self, sql: &str, params: &[Param]) -> bool {
        self.text == sql && self.params == params
    }

    pub(super) fn rows(self) -> Result<Vec<Row>, Error> {
        self.reply.map(|reply| match reply {
            Reply::Rows(rows) => rows,
            Reply::Messages(_) => Vec::new(),
        })
    }
}
