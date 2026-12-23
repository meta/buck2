%% Copyright (c) Meta Platforms, Inc. and affiliates.
%%
%% This source code is licensed under both the MIT license found in the
%% LICENSE-MIT file in the root directory of this source tree and the Apache
%% License, Version 2.0 found in the LICENSE-APACHE file in the root directory
%% of this source tree.

%% @format
-module(test_binary_SUITE).

-export([all/0]).
-export([
    test_provider_callbacks/1,
    test_post_listing_optional/1,
    test_post_listing_errors/1,
    test_post_listing_invalid_return/1,
    test_post_listing_invalid_names/1,
    test_listing_providers/1,
    test_listing_preserves_order/1,
    test_listing_filters_all/1,
    test_listing_stages_prebuilt_artifact/1,
    test_listing_artifact_errors/1,
    test_listing_output_file_matches_result/1,
    test_listing_ignores_runtime_env/1,
    test_run_artifact_errors/1,
    test_run_selects_from_artifact/1,
    test_run_parent_vm_providers/1,
    test_list_and_run_artifact_errors/1
]).

% elp:ignore WA003 (better_assertions) - Open Source
-include_lib("stdlib/include/assert.hrl").
-include_lib("common/include/tpx_records.hrl").
-include_lib("common/include/buck_ct_records.hrl").

all() ->
    [
        test_provider_callbacks,
        test_post_listing_optional,
        test_post_listing_errors,
        test_post_listing_invalid_return,
        test_post_listing_invalid_names,
        test_listing_providers,
        test_listing_preserves_order,
        test_listing_filters_all,
        test_listing_stages_prebuilt_artifact,
        test_listing_artifact_errors,
        test_listing_output_file_matches_result,
        test_listing_ignores_runtime_env,
        test_run_artifact_errors,
        test_run_selects_from_artifact,
        test_run_parent_vm_providers,
        test_list_and_run_artifact_errors
    ].

test_provider_callbacks(_Config) ->
    InitState = #init_provider_state{
        output_dir = "unused", suite = provider_listing_SUITE, raw_target = ~"test_binary_SUITE"
    },
    ?assertEqual({list_test, #{}}, buck_ct_provider:do_init({list_test, []}, InitState)),
    Provider = {list_test, #{state => unchanged}},
    ?assertEqual(Provider, buck_ct_provider:do_pre_listing(Provider)),
    ?assertEqual(Provider, buck_ct_provider:do_pre_running(Provider)),
    ?assertEqual(Provider, buck_ct_provider:do_post_running(Provider)),
    ?assertEqual(Provider, buck_ct_provider:do_terminate(Provider)),
    ?assertEqual({listing_provider, updated}, buck_ct_provider:do_pre_listing({listing_provider, update})),
    ?assertEqual({listing_provider, unexpected}, buck_ct_provider:do_pre_listing({listing_provider, unexpected})).

test_post_listing_optional(_Config) ->
    TestNames = test_names(),
    Provider = {list_test, #{state => unchanged}},
    ?assertEqual({Provider, TestNames}, buck_ct_provider:do_post_listing(Provider, TestNames)),
    ?assertEqual({Provider, []}, buck_ct_provider:do_post_listing(Provider, [])).

test_post_listing_errors(_Config) ->
    ?assertThrow(
        {error_in_provider, {listing_provider, test_error}},
        buck_ct_provider:do_post_listing({listing_provider, error}, test_names())
    ),
    ?assertThrow(
        {crash_in_provider, {error, test_crash, _}},
        buck_ct_provider:do_post_listing({listing_provider, crash}, test_names())
    ).

test_post_listing_invalid_return(_Config) ->
    ?assertError(
        {invalid_post_listing_return, listing_provider, unexpected, ~"expected {ok, [binary()], State}"},
        buck_ct_provider:do_post_listing({listing_provider, unexpected}, test_names())
    ),
    ?assertError(
        {invalid_post_listing_return, listing_provider, {ok, invalid_list, invalid_list},
            ~"expected {ok, [binary()], State}"},
        buck_ct_provider:do_post_listing({listing_provider, invalid_list}, test_names())
    ).

test_post_listing_invalid_names(_Config) ->
    ?assertError(
        {invalid_test_name_from_provider, listing_provider, invalid_test_name, ~"expected a binary"},
        buck_ct_provider:do_post_listing({listing_provider, invalid_test_name}, test_names())
    ),
    ?assertError(
        {unknown_test_name_from_provider, listing_provider, ~".missing"},
        buck_ct_provider:do_post_listing({listing_provider, unknown_test_name}, test_names())
    ).

test_listing_providers(Config) ->
    [TopTest, GroupTest, NestedTest] = TestNames = test_names(),
    OutputDir = proplists:get_value(priv_dir, Config),
    Providers = [
        {listing_provider, provider_args(TestNames, [TopTest, NestedTest], "first")},
        {list_test, []},
        {listing_provider, provider_args([TopTest, NestedTest], [NestedTest], "second")}
    ],
    run_test_binary(Providers, OutputDir, ["produce-listing", "--output-dir", OutputDir]),
    {ok, Result} = file:read_file(filename:join(OutputDir, "result")),
    ?assertEqual(
        #{
            <<"testcase">> => NestedTest,
            <<"filter">> => NestedTest,
            <<"breakpoint">> => #{
                <<"type">> => <<"function">>, <<"functionName">> => <<"provider_listing_SUITE:test_pass/1">>
            }
        },
        json:decode(Result)
    ),
    ?assertNotEqual(GroupTest, NestedTest),
    ?assertEqual({ok, term_to_binary([TopTest, NestedTest])}, file:read_file(filename:join(OutputDir, "first"))),
    ?assertEqual({ok, term_to_binary([NestedTest])}, file:read_file(filename:join(OutputDir, "second"))).

test_listing_preserves_order(Config) ->
    TestNames = test_names(),
    OutputDir = proplists:get_value(priv_dir, Config),
    SuiteSourcePath = ~"test/fixtures/provider_listing_SUITE.erl",
    Providers = [{listing_provider, provider_args(TestNames, lists:reverse(TestNames), "reversed")}],
    run_test_binary(Providers, OutputDir, ["produce-listing", "--output-dir", OutputDir], SuiteSourcePath),
    {ok, Result} = file:read_file(filename:join(OutputDir, "result")),
    ListedTests = [json:decode(Line) || Line <- binary:split(Result, <<"\n">>, [global, trim_all])],
    ?assertEqual(
        [
            #{
                <<"testcase">> => TestName,
                <<"filter">> => TestName,
                <<"filename">> => SuiteSourcePath,
                <<"start_line">> => 19,
                <<"breakpoint">> => #{
                    <<"type">> => <<"function">>, <<"functionName">> => <<"provider_listing_SUITE:test_pass/1">>
                }
            }
         || TestName <- TestNames
        ],
        ListedTests
    ).

test_listing_filters_all(Config) ->
    OutputDir = proplists:get_value(priv_dir, Config),
    Providers = [{listing_provider, provider_args(test_names(), [], "empty")}, {list_test, []}],
    run_test_binary(Providers, OutputDir, ["produce-listing", "--output-dir", OutputDir]),
    ?assertEqual({ok, <<>>}, file:read_file(filename:join(OutputDir, "result"))),
    ?assertEqual({ok, term_to_binary([])}, file:read_file(filename:join(OutputDir, "empty"))).

test_listing_stages_prebuilt_artifact(Config) ->
    % The stored listing is served byte-exact without running suite callbacks,
    % regardless of stage-time environment; empty bytes stage as-is.
    PrivDir = proplists:get_value(priv_dir, Config),
    LiveDir = filename:join(PrivDir, "staged_live"),
    ok = filelib:ensure_path(filename:join(LiveDir, "placeholder")),
    TestNames = test_names(),
    run_test_binary(
        [{listing_provider, provider_args(TestNames, TestNames, "live")}],
        LiveDir,
        ["produce-listing", "--output-dir", LiveDir]
    ),
    {ok, Artifact} = file:read_file(filename:join(LiveDir, "result")),
    StagedDir = filename:join(PrivDir, "staged_cached"),
    ok = filelib:ensure_path(filename:join(StagedDir, "placeholder")),
    ArtifactFile = filename:join(PrivDir, "staged_artifact"),
    ok = file:write_file(ArtifactFile, Artifact, [raw, binary]),
    % Providers that crash on any callback: staging must not run them, and a
    % hostile stage-time environment must not change the served bytes.
    os:putenv("CT_BUILD_LISTING_TEST_VAR", "staged"),
    try
        run_test_binary(
            [{listing_provider, []}],
            StagedDir,
            ["list", "--output-dir", StagedDir],
            undefined,
            ArtifactFile
        )
    after
        os:unsetenv("CT_BUILD_LISTING_TEST_VAR")
    end,
    ?assertEqual({ok, Artifact}, file:read_file(filename:join(StagedDir, "result"))),
    ?assertEqual({error, enoent}, file:read_file(filename:join(StagedDir, "staged"))),
    EmptyFile = filename:join(PrivDir, "empty_artifact"),
    ok = file:write_file(EmptyFile, <<>>, [raw, binary]),
    EmptyDir = filename:join(PrivDir, "staged_empty"),
    ok = filelib:ensure_path(filename:join(EmptyDir, "placeholder")),
    run_test_binary(
        [{listing_provider, []}],
        EmptyDir,
        ["list", "--output-dir", EmptyDir],
        undefined,
        EmptyFile
    ),
    ?assertEqual({ok, <<>>}, file:read_file(filename:join(EmptyDir, "result"))).

test_listing_artifact_errors(Config) ->
    % A missing or omitted artifact must fail loudly: with healthy providers
    % below, any failure can only come from the loud artifact errors, and no
    % silent fallback may write live results.
    PrivDir = proplists:get_value(priv_dir, Config),
    TestNames = test_names(),
    lists:foreach(
        fun({Tag, ArtifactArg}) ->
            StagedDir = filename:join(PrivDir, "staged_" ++ Tag),
            ok = filelib:ensure_path(filename:join(StagedDir, "placeholder")),
            Outcome =
                try
                    run_test_binary(
                        [{listing_provider, provider_args(TestNames, TestNames, Tag)}],
                        StagedDir,
                        ["list", "--output-dir", StagedDir],
                        undefined,
                        ArtifactArg
                    ),
                    succeeded
                catch
                    _:_ -> failed
                end,
            ?assertEqual(failed, Outcome),
            ?assertEqual({error, enoent}, file:read_file(filename:join(StagedDir, "result"))),
            ?assertEqual({error, enoent}, file:read_file(filename:join(StagedDir, Tag)))
        end,
        [{"missing", filename:join(PrivDir, "no_such_artifact")}, {"omitted", undefined}]
    ).

test_listing_output_file_matches_result(Config) ->
    % The build-action flag writes the same bytes to the declared file, so the
    % action can depend on the file alone.
    OutputDir = proplists:get_value(priv_dir, Config),
    TestNames = test_names(),
    OutputFile = filename:join(OutputDir, "declared_result"),
    run_test_binary(
        [{listing_provider, provider_args(TestNames, TestNames, "outfile")}],
        OutputDir,
        ["produce-listing", "--output-dir", OutputDir, "--listing-output-file", OutputFile]
    ),
    {ok, Result} = file:read_file(filename:join(OutputDir, "result")),
    ?assertEqual({ok, Result}, file:read_file(OutputFile)),
    ?assertEqual({ok, term_to_binary(TestNames)}, file:read_file(filename:join(OutputDir, "outfile"))).

test_listing_ignores_runtime_env(Config) ->
    % Discovery is fixed at build time: the provider reacts to the test env
    % var (the two produces differ), yet staging the first artifact under the
    % second env serves identical bytes.
    PrivDir = proplists:get_value(priv_dir, Config),
    FirstDir = filename:join(PrivDir, "env_first"),
    SecondDir = filename:join(PrivDir, "env_second"),
    StagedDir = filename:join(PrivDir, "env_staged"),
    ok = filelib:ensure_path(filename:join(FirstDir, "placeholder")),
    ok = filelib:ensure_path(filename:join(SecondDir, "placeholder")),
    ok = filelib:ensure_path(filename:join(StagedDir, "placeholder")),
    TestNames = test_names(),
    Providers = [{listing_provider, provider_args(TestNames, TestNames, "env")}],
    run_test_binary(Providers, FirstDir, ["produce-listing", "--output-dir", FirstDir]),
    os:putenv("CT_BUILD_LISTING_TEST_VAR", "second"),
    try
        run_test_binary(Providers, SecondDir, ["produce-listing", "--output-dir", SecondDir]),
        {ok, First} = file:read_file(filename:join(FirstDir, "result")),
        {ok, Second} = file:read_file(filename:join(SecondDir, "result")),
        ?assertNotEqual(First, Second),
        ArtifactFile = filename:join(PrivDir, "env_artifact"),
        ok = file:write_file(ArtifactFile, First, [raw, binary]),
        run_test_binary(Providers, StagedDir, ["list", "--output-dir", StagedDir], undefined, ArtifactFile),
        ?assertEqual({ok, First}, file:read_file(filename:join(StagedDir, "result")))
    after
        os:unsetenv("CT_BUILD_LISTING_TEST_VAR")
    end.

test_run_artifact_errors(Config) ->
    % The run command has no discovery of its own: without a readable
    % artifact whose lines each carry a binary testcase, it must fail
    % instead of re-enumerating.
    PrivDir = proplists:get_value(priv_dir, Config),
    GarbageFile = filename:join(PrivDir, "run_garbage_artifact"),
    ok = file:write_file(GarbageFile, <<"not json\n">>, [raw, binary]),
    NoTestCaseFile = filename:join(PrivDir, "run_no_testcase_artifact"),
    ok = file:write_file(NoTestCaseFile, <<"{\"filter\":\".test_pass\"}\n">>, [raw, binary]),
    TestNames = test_names(),
    lists:foreach(
        fun({Tag, ArtifactArg}) ->
            RunDir = filename:join(PrivDir, "run_" ++ Tag),
            ok = filelib:ensure_path(filename:join(RunDir, "placeholder")),
            Outcome =
                try
                    run_test_binary(
                        [{listing_provider, provider_args(TestNames, TestNames, Tag)}],
                        RunDir,
                        ["run", "--output-dir", RunDir, ".test_pass"],
                        undefined,
                        ArtifactArg
                    ),
                    succeeded
                catch
                    _:_ -> failed
                end,
            ?assertEqual(failed, Outcome),
            ?assertEqual({error, enoent}, file:read_file(filename:join(RunDir, "test_results.json"))),
            ?assertEqual({error, enoent}, file:read_file(filename:join(RunDir, Tag)))
        end,
        [{"missing", undefined}, {"garbage", GarbageFile}, {"notestcase", NoTestCaseFile}]
    ).

test_run_selects_from_artifact(Config) ->
    % The run command executes the artifact's membership, not a fresh
    % discovery: with two listed cases (one in a non-latin1 group) and three
    % requested, exactly those two run.
    PrivDir = proplists:get_value(priv_dir, Config),
    RunDir = filename:join(PrivDir, "run_selected"),
    ok = filelib:ensure_path(filename:join(RunDir, "placeholder")),
    [TopTest, _Skipped, GroupedTest] = TestNames = test_names(),
    ArtifactFile = filename:join(PrivDir, "selected_artifact"),
    Breakpoint = #{type => function, functionName => <<"provider_listing_SUITE:test_pass/1">>},
    ok = file:write_file(
        ArtifactFile,
        [
            json:encode(#{testcase => TopTest, filter => TopTest, breakpoint => Breakpoint}),
            $\n,
            json:encode(#{testcase => GroupedTest, filter => GroupedTest, breakpoint => Breakpoint}),
            $\n
        ],
        [raw, binary]
    ),
    Requested = [
        begin
            Converted = unicode:characters_to_list(TestName),
            % Test names are valid UTF-8; fail loudly rather than running a
            % silently narrowed selection.
            case io_lib:char_list(Converted) of
                true -> Converted;
                false -> error({test_name_not_convertible, TestName})
            end
        end
     || TestName <- TestNames
    ],
    run_test_binary(
        [{listing_provider, provider_args(TestNames, TestNames, "selected")}],
        RunDir,
        ["run", "--output-dir", RunDir] ++ Requested,
        undefined,
        ArtifactFile
    ),
    {ok, ResultsData} = file:read_file(filename:join(RunDir, "test_results.json")),
    FinishedNames = lists:filtermap(
        fun(Line) ->
            case json:decode(Line) of
                #{<<"finish">> := #{<<"name">> := Name, <<"status">> := 0}} -> {true, Name};
                _ -> false
            end
        end,
        binary:split(ResultsData, ~"\n", [global, trim_all])
    ),
    ?assertEqual(2, length(FinishedNames)),
    ?assert(lists:member(TopTest, FinishedNames)),
    ?assert(lists:member(GroupedTest, FinishedNames)),
    ?assertNot(lists:member(~"outer.test_pass", FinishedNames)),
    ?assertEqual({ok, term_to_binary(TestNames)}, file:read_file(filename:join(RunDir, "selected"))).

test_run_parent_vm_providers(Config) ->
    % `run` executes provider init/2 + terminate/1 on the parent VM before
    % test_runner:run_tests/6 (without loading the suite BEAM or calling
    % pre_listing/1 or post_listing/2), so parent-VM side effects survive even
    % when CT never starts.
    PrivDir = proplists:get_value(priv_dir, Config),
    RunDir = filename:join(PrivDir, "parent_provider_run"),
    NoTestsDir = filename:join(PrivDir, "parent_provider_no_tests"),
    ok = filelib:ensure_path(filename:join(RunDir, "placeholder")),
    ok = filelib:ensure_path(filename:join(NoTestsDir, "placeholder")),
    [TopTest | _] = TestNames = test_names(),
    ArtifactFile = filename:join(PrivDir, "parent_provider_artifact"),
    Breakpoint = #{type => function, functionName => <<"provider_listing_SUITE:test_pass/1">>},
    ok = file:write_file(
        ArtifactFile,
        [json:encode(#{testcase => TopTest, filter => TopTest, breakpoint => Breakpoint}), $\n],
        [raw, binary]
    ),
    Provider =
        {listing_provider, [
            #{
                expected => TestNames,
                filtered => TestNames,
                output_file => "lifecycle",
                forbid_listing => true,
                record_lifecycle => true
            }
        ]},
    {ok, ExpectedRoot} = file:get_cwd(),
    PrevProjectRoot = os:getenv("PROJECT_ROOT"),
    os:unsetenv("PROJECT_ROOT"),
    try
        run_test_binary(
            [Provider],
            RunDir,
            ["run", "--output-dir", RunDir, ".test_pass"],
            undefined,
            ArtifactFile
        ),
        {ok, [ParentEntry, ChildEntry]} = file:consult(filename:join(RunDir, "lifecycle")),
        #{
            phase := parent,
            pid := ParentPid,
            output_dir := ParentOutDir,
            suite := provider_listing_SUITE,
            suite_loaded := false,
            project_root := ExpectedRoot,
            raw_target := ~"test_binary_SUITE"
        } = ParentEntry,
        ?assertEqual(filename:absname(RunDir), ParentOutDir),
        #{phase := child, pid := ChildPid} = ChildEntry,
        ?assertNotEqual(ParentPid, ChildPid),

        % Fail before ct_executor launches (no tests requested): parent-VM
        % init/2 + terminate/1 must still have written its output.
        NoTestsOutcome =
            try
                run_test_binary(
                    [Provider],
                    NoTestsDir,
                    ["run", "--output-dir", NoTestsDir],
                    undefined,
                    ArtifactFile
                ),
                succeeded
            catch
                _:_ -> failed
            end,
        ?assertEqual(failed, NoTestsOutcome),
        {ok, [OnlyParentEntry]} = file:consult(filename:join(NoTestsDir, "lifecycle")),
        ?assertMatch(
            #{
                phase := parent,
                output_dir := NoTestsDir,
                suite := provider_listing_SUITE,
                suite_loaded := false,
                project_root := ExpectedRoot
            },
            OnlyParentEntry
        )
    after
        case PrevProjectRoot of
            false -> os:unsetenv("PROJECT_ROOT");
            Val -> os:putenv("PROJECT_ROOT", Val)
        end
    end.

test_list_and_run_artifact_errors(Config) ->
    % The one-shot runner requires the artifact too: a missing flag or a
    % malformed artifact must fail loudly, never fall back to live listing.
    PrivDir = proplists:get_value(priv_dir, Config),
    GarbageFile = filename:join(PrivDir, "oneshot_artifact"),
    ok = file:write_file(GarbageFile, <<"not json\n">>, [raw, binary]),
    TestNames = test_names(),
    lists:foreach(
        fun({Tag, ArtifactArg}) ->
            RunDir = filename:join(PrivDir, "oneshot_" ++ Tag),
            ok = filelib:ensure_path(filename:join(RunDir, "placeholder")),
            Outcome =
                try
                    run_test_binary(
                        [{listing_provider, provider_args(TestNames, TestNames, "oneshot")}],
                        RunDir,
                        [],
                        undefined,
                        ArtifactArg
                    ),
                    succeeded
                catch
                    _:_ -> failed
                end,
            ?assertEqual(failed, Outcome)
        end,
        [{"missing", undefined}, {"garbage", GarbageFile}]
    ).

-spec test_names() -> buck_ct_provider:test_names().
test_names() ->
    [~".test_pass", ~"outer.test_pass", ~"outer:inner_🫠.test_pass"].

-spec provider_args(Expected, Filtered, OutputFile) -> listing_provider:args() when
    Expected :: buck_ct_provider:test_names(),
    Filtered :: buck_ct_provider:test_names(),
    OutputFile :: string().
provider_args(Expected, Filtered, OutputFile) ->
    [#{expected => Expected, filtered => Filtered, output_file => OutputFile}].

-spec run_test_binary(Providers, OutputDir, Args) -> ok when
    Providers :: [{module(), listing_provider:args()}],
    OutputDir :: file:filename(),
    Args :: [string()].
run_test_binary(Providers, OutputDir, Args) ->
    run_test_binary(Providers, OutputDir, Args, undefined).

-spec run_test_binary(Providers, OutputDir, Args, SuiteSourcePath) -> ok when
    Providers :: [{module(), listing_provider:args()}],
    OutputDir :: file:filename(),
    Args :: [string()],
    SuiteSourcePath :: binary() | undefined.
run_test_binary(Providers, OutputDir, Args, SuiteSourcePath) ->
    run_test_binary(Providers, OutputDir, Args, SuiteSourcePath, undefined).

-spec run_test_binary(Providers, OutputDir, Args, SuiteSourcePath, ListingArtifact) -> ok when
    Providers :: [{module(), listing_provider:args()}],
    OutputDir :: file:filename(),
    Args :: [string()],
    SuiteSourcePath :: binary() | undefined,
    ListingArtifact :: file:filename() | undefined.
run_test_binary(Providers, OutputDir, Args, SuiteSourcePath, ListingArtifact) ->
    {ok, [[_ProgName | ErlFlags]]} = init:get_argument(progname),
    % progname is only the launcher's basename on OTP 29+, so resolve erl from the running installation
    ErlExec = filename:join([code:root_dir(), "bin", "erl"]),
    CodePaths = [common_util:filename_all_to_filename(filename:absname(Path)) || Path <- code:get_path()],
    TestInfoFile = filename:join(OutputDir, "test_info.json"),
    ok = test_info:write_to_file(TestInfoFile, #test_info{
        dependencies = CodePaths,
        test_suite = common_util:unicode_characters_to_binary(
            filename:absname(code:which(provider_listing_SUITE))
        ),
        suite_source_path = SuiteSourcePath,
        config_files = [],
        providers = Providers,
        ct_opts = [],
        erl_cmd = [list_to_binary(ErlExec)],
        extra_flags = [],
        common_app_env = #{},
        artifact_annotation_mfa = fun artifact_annotations:default_annotation/1,
        raw_target = ~"test_binary_SUITE",
        trampolines = []
    }),
    Port = open_port({spawn_executable, ErlExec}, [
        binary,
        exit_status,
        stderr_to_stdout,
        % Never inherit a results-output redirection: spawned runs must write
        % next to their own output dir, as the assertions expect.
        {env, [{"TEST_RESULTS_OUTPUT_FILE", false}]},
        {args,
            ErlFlags ++ ["-pa" | CodePaths] ++
                [
                    "-noshell",
                    "-s",
                    "test_binary",
                    "main",
                    "-extra",
                    "--test-info-file",
                    TestInfoFile
                ] ++ listing_artifact_args(ListingArtifact) ++ Args}
    ]),
    collect_port_output(Port, <<>>).

-spec listing_artifact_args(ListingArtifact) -> [string()] when
    ListingArtifact :: file:filename() | undefined.
listing_artifact_args(undefined) ->
    [];
listing_artifact_args(Artifact) ->
    ["--listing-artifact", Artifact].

-spec collect_port_output(Port, Output) -> ok when
    Port :: port(),
    Output :: binary().
collect_port_output(Port, Output) ->
    receive
        {Port, {data, Data}} -> collect_port_output(Port, <<Output/binary, Data/binary>>);
        {Port, {exit_status, 0}} -> ok;
        {Port, {exit_status, Status}} -> ct:fail({listing_failed, Status, Output})
    after 30000 ->
        port_close(Port),
        ct:fail({listing_timeout, Output})
    end.
