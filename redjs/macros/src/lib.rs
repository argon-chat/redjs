//! JSC uses SysV on Windows x64 and the platform C ABI on Unix.
//! Emit target cfgs rather than inspecting the proc-macro host: cross builds
//! must select the ABI of the application, not the compiler's machine.

use proc_macro::{Delimiter, Group, Ident, Literal, TokenStream, TokenTree};

#[proc_macro_attribute]
pub fn host_fn(arguments: TokenStream, item: TokenStream) -> TokenStream {
    expand(arguments, item, true)
}

#[proc_macro_attribute]
pub fn native_host_fn(arguments: TokenStream, item: TokenStream) -> TokenStream {
    expand(arguments, item, false)
}

fn expand(arguments: TokenStream, item: TokenStream, check_termination: bool) -> TokenStream {
    if !arguments.is_empty() {
        return "compile_error!(\"host_fn takes no arguments\");"
            .parse()
            .unwrap();
    }
    fn with_abi(item: TokenStream, abi: &str) -> TokenStream {
        let mut output = TokenStream::new();
        let mut inserted = false;
        for token in item {
            if !inserted && matches!(&token, TokenTree::Ident(name) if name.to_string() == "fn") {
                output.extend([
                    TokenTree::Ident(Ident::new("extern", token.span())),
                    TokenTree::Literal(Literal::string(abi)),
                ]);
                inserted = true;
            }
            output.extend([token]);
        }
        if !inserted {
            return "compile_error!(\"host_fn requires a function\");"
                .parse()
                .unwrap();
        }
        output
    }
    let mut signature = false;
    let mut global = None;
    let item: TokenStream = item
        .into_iter()
        .map(|token| {
            if !check_termination {
                return token;
            }
            match token {
                TokenTree::Ident(ref name) if name.to_string() == "fn" => signature = true,
                TokenTree::Group(ref args)
                    if signature && args.delimiter() == Delimiter::Parenthesis =>
                {
                    signature = false;
                    let mut params: Vec<_> = args.stream().into_iter().collect();
                    for arg in &mut params {
                        if matches!(arg, TokenTree::Ident(name) if name.to_string() == "mut") {
                            continue;
                        }
                        if matches!(arg, TokenTree::Ident(name) if name.to_string() == "_") {
                            *arg = Ident::new("__redjs_global", arg.span()).into();
                        }
                        global = Some(arg.clone());
                        break;
                    }
                    let mut list = Group::new(Delimiter::Parenthesis, params.into_iter().collect());
                    list.set_span(args.span());
                    return list.into();
                }
                TokenTree::Group(ref body) if body.delimiter() == Delimiter::Brace => {
                    if let Some(g) = global.take() {
                        return checked_body(body, g);
                    }
                }
                _ => {}
            }
            token
        })
        .collect();
    let mut output: TokenStream = "#[cfg(all(target_os = \"windows\", target_arch = \"x86_64\"))]"
        .parse()
        .unwrap();
    output.extend(with_abi(item.clone(), "sysv64"));
    output.extend(
        "#[cfg(not(all(target_os = \"windows\", target_arch = \"x86_64\")))]"
            .parse::<TokenStream>()
            .unwrap(),
    );
    output.extend(with_abi(item, "C"));
    output
}

// A nested C API call can clear JSC's termination exception. Restore it
// on every return, after the callback's own locals have been dropped.
fn checked_body(group: &Group, global: TokenTree) -> TokenTree {
    let mut body: TokenStream = r#"
        struct CheckTermination(*mut ::core::ffi::c_void);
        impl ::core::ops::Drop for CheckTermination {
            #[inline(always)]
            fn drop(&mut self) {
                unsafe extern "C" { fn rjs_check_termination(g: *mut ::core::ffi::c_void); }
                unsafe { rjs_check_termination(self.0) }
            }
        }
        let _check_termination = CheckTermination
    "#
    .parse()
    .unwrap();
    body.extend([TokenTree::Group(Group::new(
        Delimiter::Parenthesis,
        global.into(),
    ))]);
    body.extend(";".parse::<TokenStream>().unwrap());
    body.extend(group.stream());
    let mut checked = Group::new(Delimiter::Brace, body);
    checked.set_span(group.span());
    checked.into()
}
