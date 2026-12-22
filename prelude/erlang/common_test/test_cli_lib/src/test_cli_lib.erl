%% Copyright (c) Meta Platforms, Inc. and affiliates.
%%
%% This source code is licensed under both the MIT license found in the
%% LICENSE-MIT file in the root directory of this source tree and the Apache
%% License, Version 2.0 found in the LICENSE-APACHE file in the root directory
%% of this source tree.

%% @format
-module(test_cli_lib).
-moduledoc """
Entrypoint for the interactive Common Test shell.
""".
-typing([eqwalizer]).
-compile(warn_missing_spec_all).

%% Public API
-export([start/0, add_dependencies_to_code_path/0]).

-include_lib("common/include/buck_ct_records.hrl").

-spec start() -> ok.
start() ->
    case application:load(test_cli_lib) of
        ok -> ok;
        {error, {already_loaded, test_cli_lib}} -> ok
    end,
    add_dependencies_to_code_path(),

    case application:get_env(test_cli_lib, preamble) of
        undefined ->
            standard_preamble();
        {ok, Preamble} when is_binary(Preamble) ->
            case try_execute_preamble(Preamble) of
                ok ->
                    ok;
                error ->
                    erlang:halt(1)
            end
    end.

-spec add_dependencies_to_code_path() -> ok.
add_dependencies_to_code_path() ->
    case application:get_env(test_cli_lib, test_info_file) of
        undefined ->
            ok;
        {ok, TestInfoFile} when is_binary(TestInfoFile) ->
            #test_info{dependencies = Dependencies, test_suite = TestSuite} =
                test_info:load_from_file(TestInfoFile),
            SuiteDir = common_util:filename_all_to_filename(
                test_info:make_path_absolute(filename:dirname(TestSuite))
            ),
            BootPaths = code_path_up_to(SuiteDir, code:get_path()),
            ok = code:add_pathsa(Dependencies),
            ok = code:add_pathsa(lists:reverse(BootPaths)),
            ok
    end.

-spec code_path_up_to(file:filename(), [file:filename()]) -> [file:filename()].
code_path_up_to(Dir, CodePath) ->
    code_path_up_to(Dir, CodePath, []).

-spec code_path_up_to(file:filename(), [file:filename()], [file:filename()]) -> [file:filename()].
code_path_up_to(Dir, [], _Acc) ->
    [Dir];
code_path_up_to(Dir, [Dir | _Rest], Acc) ->
    lists:reverse([Dir | Acc]);
code_path_up_to(Dir, [Path | Rest], Acc) ->
    code_path_up_to(Dir, Rest, [Path | Acc]).

-spec standard_preamble() -> ok.
standard_preamble() ->
    test:info(),
    test:ensure_initialized(),
    test:start_shell(),
    ok.

-spec try_execute_preamble(binary()) -> ok | error.
try_execute_preamble(Preamble) ->
    try
        Tokens =
            case erl_scan:string(binary_to_list(Preamble)) of
                {ok, Toks, _} ->
                    Toks;
                {error, {Line1, Module1, Reason1}, _} ->
                    throw({bad_preamble, "Lexical error at line ~p: ~s~n", [Line1, Module1:format_error(Reason1)]})
            end,
        Exprs =
            case erl_parse:parse_exprs(Tokens) of
                {ok, Es} ->
                    Es;
                {error, {Line2, Module2, Reason2}} ->
                    throw({bad_preamble, "Parse error at line ~p: ~s~n", [Line2, Module2:format_error(Reason2)]})
            end,
        {value, _Result, _Bindings} = erl_eval:exprs(Exprs, []),
        ok
    catch
        throw:{bad_preamble, ErrorFmt, Args} ->
            io:format(ErrorFmt, Args),
            error
    end.
