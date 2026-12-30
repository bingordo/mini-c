//! Opt-in direct internal-CPP -> Mini-C parser/checker integration.
//!
//! This bypasses the complete expanded-C String. The preprocessor's bounded
//! worker produces tokens with Arc-backed spellings; the parser asks for only
//! the next token, keeping typedef classification in the syntax frontend.
//!
//! SourceMap still loads each input/header fully. The fail-fast checker
//! discards consumed token origins at external-item boundaries, retaining
//! lookahead and any deferred inline diagnostics.
use mini_c_preprocess::{self as preprocess, internal_rcc::{stream, CppTokens}};
use mini_c_sema::{CheckedItem, Checker, Target};
use mini_c_syntax::{
    diag::Diagnostic,
    parser::Parser,
    stream::ItemSource,
};
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use preprocess::token_origins::TokenOrigins;
use mini_c_syntax::source::SourceFile;

fn render(origins: &TokenOrigins, path: &str, error: &Diagnostic, level: &str) -> String {
    super::render_diagnostic(&SourceFile::new(path, ""), None, origins, error, level, "")
}

pub(super) fn check(
    path: &str, config: &preprocess::Config, max_errors: Option<usize>,mode:mini_c_syntax::parser::GnuExtensions,
) -> Result<(), String> {
    let stream = stream::start(Path::new(path), &config.args)?;
    let origins = Rc::new(RefCell::new(TokenOrigins::default()));
    let pack_policy = Rc::new(RefCell::new(mini_c_syntax::pack::SourcePackPolicy::default()));
    let source = CppTokens::new(stream, Rc::clone(&origins)).with_pack_policy(Rc::clone(&pack_policy));
    // Unknown end offset is updated from the actually pulled tokens.
    let mut parser = Parser::from_parser_token_source(source, 0)
        .with_expression_spans().with_gnu_extensions(mode);
    let mut checker = Checker::new(Target::default())
        .expect("valid default target");
    checker.set_shared_pack_policy(pack_policy);
    if let Some(limit) = max_errors {
        let errors = mini_c_sema::diagnose_stream_recovering(
            &mut parser, &mut checker, limit,
        );
        if errors.is_empty() {
            return Ok(());
        }
        return Err(errors.into_iter().map(|error| {
            render(&origins.borrow(), path, &error, &format!("error[{}]", error.code.as_str()))
        }).collect::<Vec<_>>().join("\n"));
    }
    loop {
        let checked = parser.next_item().and_then(|item| {
            item.map(|item| checker.check_item(item)).transpose()
        });
        match checked {
            Ok(Some(item)) => {
                let name = match &item {
                    CheckedItem::Declaration(decl) => Some(decl.name.as_str()),
                    CheckedItem::Function(func) => Some(func.name.as_str()),
                    _ => None,
                };
                let mut origins = origins.borrow_mut();
                if let Some(name) = name {
                    for span in checker.deferred_inline_diagnostic_spans(name).into_iter().flatten() {
                        origins.pin_offset(span.lo);
                    }
                }
                origins.discard_before(parser.origin_retention_start());
            }
            Ok(None) => return checker.finish_translation_unit().map_err(|error| {
                render(&origins.borrow(), path, &error, "error")
            }),
            Err(error) => {
                return Err(render(&origins.borrow(), path, &error, "error"));
            }
        }
    }
}
