%% Copyright (c) Meta Platforms, Inc. and affiliates.
%%
%% This source code is licensed under both the MIT license found in the
%% LICENSE-MIT file in the root directory of this source tree and the Apache
%% License, Version 2.0 found in the LICENSE-APACHE file in the root directory
%% of this source tree.

%% @format
-module(listing_start_lines_SUITE).

-export([all/0]).
-export([
    beam_macro_multiclause_exact/1,
    beam_wrong_file_omitted/1,
    beam_partial_mix_keeps_valid/1,
    beam_bad_anno_keeps_valid/1,
    beam_file_directive_base_zero/1,
    beam_stripped_missing_omitted/1,
    real_provider_fixture_exact/1,
    encoder_start_line_only_with_filename/1,
    encoder_omits_line_without_filename_or_entry/1,
    encoder_preserves_shared_breakpoint/1,
    live_listing_end_to_end/1,
    live_listing_no_source_metadata/1,
    live_listing_stripped_beam_keeps_rows/1
]).

% elp:ignore WA003 (better_assertions) - Open Source
-include_lib("stdlib/include/assert.hrl").
-include_lib("common/include/tpx_records.hrl").
-include_lib("common/include/buck_ct_records.hrl").

all() ->
    [
        beam_macro_multiclause_exact,
        beam_wrong_file_omitted,
        beam_partial_mix_keeps_valid,
        beam_bad_anno_keeps_valid,
        beam_file_directive_base_zero,
        beam_stripped_missing_omitted,
        real_provider_fixture_exact,
        encoder_start_line_only_with_filename,
        encoder_omits_line_without_filename_or_entry,
        encoder_preserves_shared_breakpoint,
        live_listing_end_to_end,
        live_listing_no_source_metadata,
        live_listing_stripped_beam_keeps_rows
    ].

beam_macro_multiclause_exact(_Config) ->
    Beam = require_beam(start_line_beam_SUITE),
    SourcePath = ~"test/fixtures/start_line_beam_SUITE.erl",
    ?assertEqual(
        #{
            {start_line_beam_SUITE, all, 0} => 17,
            {start_line_beam_SUITE, macro_multi, 1} => 20,
            {start_line_beam_SUITE, plain_one, 1} => 24
        },
        listing_start_lines:start_lines_for_suite_beam(Beam, SourcePath, [
            {start_line_beam_SUITE, all, 0},
            {start_line_beam_SUITE, macro_multi, 1},
            {start_line_beam_SUITE, plain_one, 1}
        ])
    ).

beam_wrong_file_omitted(_Config) ->
    Beam = require_beam(start_line_beam_SUITE),
    Breakpoints = [
        {start_line_beam_SUITE, all, 0},
        {start_line_beam_SUITE, macro_multi, 1},
        {start_line_beam_SUITE, plain_one, 1}
    ],
    ?assertEqual(
        #{}, listing_start_lines:start_lines_for_suite_beam(Beam, ~"test/fixtures/other_SUITE.erl", Breakpoints)
    ).

beam_partial_mix_keeps_valid(_Config) ->
    Beam = require_beam(start_line_beam_SUITE),
    SourcePath = ~"test/fixtures/start_line_beam_SUITE.erl",
    ?assertEqual(
        #{{start_line_beam_SUITE, plain_one, 1} => 24},
        listing_start_lines:start_lines_for_suite_beam(Beam, SourcePath, [
            {start_line_beam_SUITE, plain_one, 1},
            {start_line_beam_SUITE, no_such_function, 2},
            {other_module, all, 0}
        ])
    ).

beam_bad_anno_keeps_valid(Config) ->
    Zero = erl_anno:new(0),
    One = erl_anno:new(1),
    Five = erl_anno:new(5),
    Forms = [
        {attribute, One, module, bad_anno_mod},
        {attribute, One, export, [{good_one, 0}, {bad_start, 0}]},
        {function, Five, good_one, 0, [{clause, Five, [], [], [{atom, Five, ok}]}]},
        {function, Zero, bad_start, 0, [{clause, Zero, [], [], [{atom, Zero, ok}]}]}
    ],
    {ok, bad_anno_mod, Bin} = compile:forms(Forms, [debug_info]),
    BeamPath = filename:join(priv_dir(Config), "bad_anno.beam"),
    ok = file:write_file(BeamPath, Bin, [raw]),
    ?assertEqual(
        #{{bad_anno_mod, good_one, 0} => 5},
        listing_start_lines:start_lines_for_suite_beam(list_to_binary(BeamPath), ~"bad_anno.erl", [
            {bad_anno_mod, good_one, 0},
            {bad_anno_mod, bad_start, 0}
        ])
    ).

beam_file_directive_base_zero(_Config) ->
    Beam = require_beam(start_line_anno_SUITE),
    SourcePath = ~"test/fixtures/start_line_anno_SUITE.erl",
    ?assertEqual(
        #{
            {start_line_anno_SUITE, good_one, 1} => 16,
            {start_line_anno_SUITE, zero_line, 1} => 1
        },
        listing_start_lines:start_lines_for_suite_beam(Beam, SourcePath, [
            {start_line_anno_SUITE, good_one, 1},
            {start_line_anno_SUITE, zero_line, 1}
        ])
    ).

beam_stripped_missing_omitted(Config) ->
    Beam = require_beam(start_line_beam_SUITE),
    Breakpoints = [{start_line_beam_SUITE, macro_multi, 1}],
    SourcePath = ~"test/fixtures/start_line_beam_SUITE.erl",
    Copy = filename:join(priv_dir(Config), "stripped_start_line_beam_SUITE.beam"),
    BeamPath =
        case unicode:characters_to_list(Beam) of
            P when is_list(P) -> P;
            _ -> error({bad_beam_path, Beam})
        end,
    {ok, Bin} = file:read_file(BeamPath, [raw]),
    ok = file:write_file(Copy, Bin, [raw]),
    {ok, {start_line_beam_SUITE, Copy}} = beam_lib:strip(Copy),
    ?assertEqual(
        #{}, listing_start_lines:start_lines_for_suite_beam(list_to_binary(Copy), SourcePath, Breakpoints)
    ),
    Missing = filename:join(priv_dir(Config), "does_not_exist.beam"),
    ?assertEqual(
        #{}, listing_start_lines:start_lines_for_suite_beam(list_to_binary(Missing), SourcePath, Breakpoints)
    ).

real_provider_fixture_exact(_Config) ->
    Beam = require_beam(provider_listing_SUITE),
    ?assertEqual(
        #{{provider_listing_SUITE, test_pass, 1} => 19},
        listing_start_lines:start_lines_for_suite_beam(
            Beam, ~"test/fixtures/provider_listing_SUITE.erl", [{provider_listing_SUITE, test_pass, 1}]
        )
    ).

encoder_start_line_only_with_filename(Config) ->
    Info = #test_spec_test_info{name = ~"t", filter = ~"t", breakpoint = {s, foo, 1}},
    Case = #test_spec_test_case{suite = ~"s", testcases = [Info]},
    StartLines = #{{s, foo, 1} => 1},

    Out = filename:join(priv_dir(Config), "with_file"),
    ok = file:make_dir(Out),
    ok = listing_interfacer:produce_json_file(Out, Case, ~"suite.erl", StartLines),
    {ok, Line} = file:read_file(filename:join(Out, "result")),
    ?assertEqual(
        #{
            <<"testcase">> => ~"t",
            <<"filter">> => ~"t",
            <<"filename">> => ~"suite.erl",
            <<"start_line">> => 1,
            <<"breakpoint">> => #{
                <<"type">> => <<"function">>, <<"functionName">> => <<"s:foo/1">>
            }
        },
        json:decode(Line)
    ),
    ?assertNot(maps:is_key(<<"end_line">>, json:decode(Line))).

encoder_omits_line_without_filename_or_entry(Config) ->
    Info = #test_spec_test_info{name = ~"t", filter = ~"t", breakpoint = {s, foo, 1}},
    Case = #test_spec_test_case{suite = ~"s", testcases = [Info]},
    StartLines = #{{s, foo, 1} => 2},

    Out = filename:join(priv_dir(Config), "no_file"),
    ok = file:make_dir(Out),
    ok = listing_interfacer:produce_json_file(Out, Case, undefined, StartLines),
    {ok, Line} = file:read_file(filename:join(Out, "result")),
    Decoded = json:decode(Line),
    ?assertNot(maps:is_key(<<"filename">>, Decoded)),
    ?assertNot(maps:is_key(<<"start_line">>, Decoded)),

    OutEntry = filename:join(priv_dir(Config), "no_entry"),
    ok = file:make_dir(OutEntry),
    ok = listing_interfacer:produce_json_file(OutEntry, Case, ~"suite.erl", #{}),
    {ok, LineEntry} = file:read_file(filename:join(OutEntry, "result")),
    DecodedEntry = json:decode(LineEntry),
    ?assertEqual(~"suite.erl", maps:get(<<"filename">>, DecodedEntry)),
    ?assertNot(maps:is_key(<<"start_line">>, DecodedEntry)).

encoder_preserves_shared_breakpoint(Config) ->
    Infos = [
        #test_spec_test_info{name = ~".test_pass", filter = ~".test_pass", breakpoint = {ps, test_pass, 1}},
        #test_spec_test_info{
            name = ~"outer.test_pass", filter = ~"outer.test_pass", breakpoint = {ps, test_pass, 1}
        }
    ],
    Case = #test_spec_test_case{suite = ~"ps", testcases = Infos},
    StartLines = #{{ps, test_pass, 1} => 19},
    Out = filename:join(priv_dir(Config), "shared"),
    ok = file:make_dir(Out),
    ok = listing_interfacer:produce_json_file(Out, Case, ~"ps.erl", StartLines),
    {ok, Result} = file:read_file(filename:join(Out, "result")),
    [L1, L2] = binary:split(Result, <<"\n">>, [global, trim_all]),
    D1 = json:decode(L1),
    D2 = json:decode(L2),
    ?assertEqual(~".test_pass", maps:get(<<"testcase">>, D1)),
    ?assertEqual(~"outer.test_pass", maps:get(<<"testcase">>, D2)),
    ?assertEqual(19, maps:get(<<"start_line">>, D1)),
    ?assertEqual(19, maps:get(<<"start_line">>, D2)).

live_listing_end_to_end(Config) ->
    OutputDir = filename:join(priv_dir(Config), "live"),
    ok = file:make_dir(OutputDir),
    TestNames = live_test_names(),
    Providers = [{listing_provider, live_provider_args(TestNames, TestNames, "kept")}],
    ok = run_live_listing(Providers, OutputDir, ~"test/fixtures/provider_listing_SUITE.erl"),
    {ok, Result} = file:read_file(filename:join(OutputDir, "result")),
    Listed = [json:decode(Line) || Line <- binary:split(Result, <<"\n">>, [global, trim_all])],
    ?assertEqual(3, length(Listed)),
    [
        begin
            ?assertEqual(~"test/fixtures/provider_listing_SUITE.erl", maps:get(<<"filename">>, Decoded)),
            ?assertEqual(19, maps:get(<<"start_line">>, Decoded)),
            ?assertNot(maps:is_key(<<"end_line">>, Decoded)),
            ?assertEqual(
                <<"provider_listing_SUITE:test_pass/1">>,
                maps:get(<<"functionName">>, maps:get(<<"breakpoint">>, Decoded))
            )
        end
     || Decoded <- Listed
    ].

live_listing_no_source_metadata(Config) ->
    OutputDir = filename:join(priv_dir(Config), "no_source"),
    ok = file:make_dir(OutputDir),
    TestNames = live_test_names(),
    Providers = [{listing_provider, live_provider_args(TestNames, TestNames, "kept")}],
    ok = run_live_listing(Providers, OutputDir, undefined),
    {ok, Result} = file:read_file(filename:join(OutputDir, "result")),
    Listed = [json:decode(Line) || Line <- binary:split(Result, <<"\n">>, [global, trim_all])],
    ?assertEqual(3, length(Listed)),
    [
        begin
            ?assertNot(maps:is_key(<<"filename">>, Decoded)),
            ?assertNot(maps:is_key(<<"start_line">>, Decoded)),
            ?assertEqual(
                <<"provider_listing_SUITE:test_pass/1">>,
                maps:get(<<"functionName">>, maps:get(<<"breakpoint">>, Decoded))
            )
        end
     || Decoded <- Listed
    ].

live_listing_stripped_beam_keeps_rows(Config) ->
    Beam = require_beam(provider_listing_SUITE),
    BeamPath =
        case unicode:characters_to_list(Beam) of
            P when is_list(P) -> P;
            _ -> error({bad_beam_path, Beam})
        end,
    {ok, Bin} = file:read_file(BeamPath, [raw]),
    BeamDir = filename:join(priv_dir(Config), "stripped_beam"),
    ok = file:make_dir(BeamDir),
    Copy = filename:join(BeamDir, "provider_listing_SUITE.beam"),
    ok = file:write_file(Copy, Bin, [raw]),
    {ok, {provider_listing_SUITE, Copy}} = beam_lib:strip(Copy),
    OutputDir = filename:join(priv_dir(Config), "stripped_live"),
    ok = file:make_dir(OutputDir),
    TestNames = live_test_names(),
    Providers = [{listing_provider, live_provider_args(TestNames, TestNames, "kept")}],
    ok = run_live_listing(
        Providers, OutputDir, ~"test/fixtures/provider_listing_SUITE.erl", list_to_binary(Copy)
    ),
    {ok, StrippedResult} = file:read_file(filename:join(OutputDir, "result")),
    Stripped = [json:decode(Line) || Line <- binary:split(StrippedResult, <<"\n">>, [global, trim_all])],
    ?assertEqual(3, length(Stripped)),
    [
        begin
            ?assertEqual(~"test/fixtures/provider_listing_SUITE.erl", maps:get(<<"filename">>, Decoded)),
            ?assertNot(maps:is_key(<<"start_line">>, Decoded)),
            ?assertEqual(
                <<"provider_listing_SUITE:test_pass/1">>,
                maps:get(<<"functionName">>, maps:get(<<"breakpoint">>, Decoded))
            )
        end
     || Decoded <- Stripped
    ].

-spec beam_bin(file:filename() | binary() | atom()) -> binary() | undefined.
beam_bin(Path) when is_list(Path) ->
    list_to_binary(Path);
beam_bin(Path) when is_binary(Path) ->
    Path;
beam_bin(_) ->
    undefined.

-spec require_beam(module()) -> binary().
require_beam(Module) ->
    case beam_bin(code:which(Module)) of
        undefined -> error({no_beam, Module});
        Beam -> Beam
    end.

-spec live_test_names() -> [binary()].
live_test_names() ->
    [~".test_pass", ~"outer.test_pass", ~"outer:inner_🫠.test_pass"].

-spec live_provider_args(Expected, Filtered, OutputFile) -> listing_provider:args() when
    Expected :: buck_ct_provider:test_names(),
    Filtered :: buck_ct_provider:test_names(),
    OutputFile :: string().
live_provider_args(Expected, Filtered, OutputFile) ->
    [#{expected => Expected, filtered => Filtered, output_file => OutputFile}].

-spec run_live_listing(Providers, OutputDir, SuiteSourcePath) -> ok when
    Providers :: [{module(), listing_provider:args()}],
    OutputDir :: file:filename(),
    SuiteSourcePath :: binary() | undefined.
run_live_listing(Providers, OutputDir, SuiteSourcePath) ->
    run_live_listing(
        Providers,
        OutputDir,
        SuiteSourcePath,
        common_util:unicode_characters_to_binary(filename:absname(code:which(provider_listing_SUITE)))
    ).

-spec run_live_listing(Providers, OutputDir, SuiteSourcePath, SuiteBeam) -> ok when
    Providers :: [{module(), listing_provider:args()}],
    OutputDir :: file:filename(),
    SuiteSourcePath :: binary() | undefined,
    SuiteBeam :: binary().
run_live_listing(Providers, OutputDir, SuiteSourcePath, SuiteBeam) ->
    {ok, [[_ProgName | ErlFlags]]} = init:get_argument(progname),
    ErlExec = filename:join([code:root_dir(), "bin", "erl"]),
    CodePaths = [common_util:filename_all_to_filename(filename:absname(Path)) || Path <- code:get_path()],
    TestInfoFile = filename:join(OutputDir, "test_info.json"),
    ok = test_info:write_to_file(TestInfoFile, #test_info{
        dependencies = CodePaths,
        test_suite = SuiteBeam,
        suite_source_path = SuiteSourcePath,
        config_files = [],
        providers = Providers,
        ct_opts = [],
        erl_cmd = [list_to_binary(ErlExec)],
        extra_flags = [],
        common_app_env = #{},
        artifact_annotation_mfa = fun artifact_annotations:default_annotation/1,
        raw_target = ~"listing_start_lines_SUITE",
        trampolines = []
    }),
    Port = open_port({spawn_executable, ErlExec}, [
        binary,
        exit_status,
        stderr_to_stdout,
        {args,
            ErlFlags ++ ["-pa" | CodePaths] ++
                [
                    "-noshell",
                    "-s",
                    "test_binary",
                    "main",
                    "-extra",
                    "--test-info-file",
                    TestInfoFile,
                    "produce-listing",
                    "--output-dir",
                    OutputDir
                ]}
    ]),
    collect_live_port_output(Port, <<>>).

-spec collect_live_port_output(Port, Output) -> ok when
    Port :: port(),
    Output :: binary().
collect_live_port_output(Port, Output) ->
    receive
        {Port, {data, Data}} -> collect_live_port_output(Port, <<Output/binary, Data/binary>>);
        {Port, {exit_status, 0}} -> ok;
        {Port, {exit_status, Status}} -> ct:fail({listing_failed, Status, Output})
    after 30000 ->
        port_close(Port),
        ct:fail({listing_timeout, Output})
    end.

-spec priv_dir(Config) -> file:filename() when Config :: proplists:proplist().
priv_dir(Config) ->
    proplists:get_value(priv_dir, Config).
