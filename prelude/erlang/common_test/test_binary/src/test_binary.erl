%% Copyright (c) Meta Platforms, Inc. and affiliates.
%%
%% This source code is licensed under both the MIT license found in the
%% LICENSE-MIT file in the root directory of this source tree and the Apache
%% License, Version 2.0 found in the LICENSE-APACHE file in the root directory
%% of this source tree.

%% @format
-module(test_binary).
-compile(warn_missing_spec_all).

-export([main/0]).

-import(common_util, [unicode_characters_to_binary/1, unicode_characters_to_list/1, filename_all_to_filename/1]).

-include_lib("common/include/buck_ct_records.hrl").
-include_lib("common/include/tpx_records.hrl").
-include_lib("kernel/include/logger.hrl").

-spec main() -> no_return().
main() ->
    Args = init:get_plain_arguments(),
    run_action_and_halt(fun() -> argparse:run(Args, cli(), #{}) end).

-spec cli() -> argparse:command().
cli() ->
    #{
        handler => fun handle_list_and_run/1,
        arguments => [
            #{
                name => test_info_file,
                long => "-test-info-file",
                type => string,
                required => true
            },
            #{
                name => edb_code,
                long => "-edb-code",
                type => string,
                default => none,
                help =>
                    "EDB code to inject for debugging. Can be actual code or the environment variable that contains the code."
            },
            #{
                name => start_epmd,
                long => "-no-epmd",
                action => {store, false},
                default => true,
                help => "Don't start epmd on a random port."
            },
            #{
                name => listing_artifact,
                long => "-listing-artifact",
                type => string,
                default => none,
                help =>
                    "Prebuilt listing artifact staged by the runtime list command. "
                    "Required: list errors without a readable artifact and never runs live listing."
            }
        ],
        commands => #{
            "list" => #{
                handler => fun handle_list/1,
                arguments => [
                    #{name => output_dir, long => "-output-dir", type => string, required => true},

                    % --json flag is now a no-op, to be removed once all callers are fixed
                    #{name => json, long => "-json", type => boolean, required => false}
                ]
            },
            "produce-listing" => #{
                % Build-only entry point invoked by the Buck ct_build_listing
                % action. Test runners must use list (staged artifact) or run.
                handler => fun handle_produce_listing/1,
                arguments => [
                    #{name => output_dir, long => "-output-dir", type => string, required => true},
                    #{
                        name => listing_output_file,
                        long => "-listing-output-file",
                        type => string,
                        required => false,
                        default => none,
                        help =>
                            "Write the listing bytes to this declared file as well, so the "
                            "build action can depend on the file alone instead of the whole "
                            "output directory."
                    }
                ]
            },
            "run" => #{
                handler => fun handle_run/1,
                arguments => [
                    #{name => output_dir, long => "-output-dir", type => string, required => true},
                    #{name => tests, type => string, nargs => list, default => []}
                ]
            }
        }
    }.

-type list_args() :: #{
    test_info_file := file:filename(),
    output_dir := file:filename(),
    listing_artifact := file:filename() | none
}.

-type produce_listing_args() :: #{
    test_info_file := file:filename(),
    output_dir := file:filename(),
    listing_artifact := file:filename() | none,
    listing_output_file := file:filename() | none
}.

-type run_args() :: #{
    test_info_file := file:filename(),
    output_dir := file:filename(),
    tests := [string()],
    start_epmd := boolean(),
    edb_code := string() | none,
    listing_artifact := file:filename() | none
}.

-type list_and_run_args() :: #{
    test_info_file := file:filename(),
    start_epmd := boolean(),
    edb_code := string() | none,
    listing_artifact := file:filename() | none
}.

-spec handle_list(Args) -> ok when
    Args :: list_args().
handle_list(Args) ->
    try
        #{output_dir := OutputDir} = Args,
        test_logger:set_up_logger(OutputDir, test_listing, no_capture_stdout),
        ok = stage_listing(Args),
        ?LOG_DEBUG("Listing done"),
        ok
    catch
        Class:Reason:StackTrace ->
            ErrorMsg = erl_error:format_exception(Class, Reason, StackTrace),
            io:format(standard_error, "Listing failed:~n~ts", [ErrorMsg]),
            erlang:halt(1)
    end.

-spec handle_produce_listing(Args) -> ok when
    Args :: produce_listing_args().
handle_produce_listing(Args) ->
    try
        #{output_dir := OutputDir} = Args,
        test_logger:set_up_logger(OutputDir, test_listing, no_capture_stdout),
        ok = listing(maps:remove(listing_output_file, Args)),
        ok = write_listing_output_file(Args),
        ?LOG_DEBUG("Listing produced"),
        ok
    catch
        Class:Reason:StackTrace ->
            ErrorMsg = erl_error:format_exception(Class, Reason, StackTrace),
            io:format(standard_error, "Producing listing failed:~n~ts", [ErrorMsg]),
            erlang:halt(1)
    end.

-spec handle_run(Args) -> ok when
    Args :: run_args().
handle_run(Args) ->
    #{output_dir := OutputDir, edb_code := EdbCode} = Args,
    LoggingType =
        case EdbCode of
            none ->
                capture_stdout;
            _ ->
                os:putenv("ERLANG_BUCK_DEBUG_PRINT", "disabled"),
                no_capture_stdout
        end,
    test_logger:set_up_logger(OutputDir, test_runner, LoggingType),
    ok = running(Args),
    ?LOG_DEBUG("Running done"),
    ok.

-spec handle_list_and_run(Args) -> ok | {exit_code, 1} when
    Args :: list_and_run_args().
handle_list_and_run(Args) ->
    %% without test runner support we run all tests and need to create our own test dir
    OutputDir = string:trim(os:cmd("mktemp -d")),
    test_logger:set_up_logger(OutputDir, test_runner, no_capture_stdout),
    os:putenv("ERLANG_BUCK_DEBUG_PRINT", "disabled"),
    case list_and_run(Args, OutputDir) of
        true ->
            io:format("~nAt least one test didn't pass!~nYou can find the test output directory here: ~ts~n", [
                OutputDir
            ]),
            {exit_code, 1};
        false ->
            ok
    end.

-spec run_action_and_halt(Action) -> no_return() when
    Action :: fun(() -> ok | {exit_code, non_neg_integer()}).
run_action_and_halt(Action) ->
    ExitCode =
        try Action() of
            ok -> 0;
            {exit_code, N} when is_integer(N) -> N
        catch
            Class:Reason:StackTrace ->
                ?LOG_ERROR(erl_error:format_exception(Class, Reason, StackTrace)),
                1
        after
            test_logger:flush()
        end,
    erlang:halt(ExitCode).

-spec load_suite(binary()) -> atom().
load_suite(SuitePath) ->
    Path = filename:rootname(filename:absname(SuitePath)),
    {module, Module} = code:load_abs(filename_all_to_filename(Path)),
    Module.

-spec get_hooks(#test_info{}) -> [module()].
get_hooks(TestInfo) ->
    Hooks = lists:append(proplists:get_all_values(ct_hooks, TestInfo#test_info.ct_opts)),
    [
        case HookSpec of
            {HookModule, _InitArguments} when is_atom(HookModule) -> HookModule;
            {HookModule, _InitArguments, Priority} when is_atom(HookModule), is_integer(Priority) -> HookModule;
            HookModule when is_atom(HookModule) -> HookModule
        end
     || HookSpec <- Hooks
    ].

-spec listing(Args) -> ok when
    Args :: list_args().
listing(Args) ->
    #{test_info_file := TestInfoFile, output_dir := OutputDir} = Args,
    TestInfo = test_info:load_from_file(TestInfoFile),
    Listing = get_listing(TestInfo, OutputDir),
    case TestInfo#test_info.suite_source_path of
        undefined ->
            listing_interfacer:produce_json_file(OutputDir, Listing, undefined);
        SuiteSourcePath ->
            StartLines = listing_start_lines:start_lines_for_suite_beam(
                TestInfo#test_info.test_suite,
                SuiteSourcePath,
                [Case#test_spec_test_info.breakpoint || Case <- Listing#test_spec_test_case.testcases]
            ),
            listing_interfacer:produce_json_file(OutputDir, Listing, SuiteSourcePath, StartLines)
    end.

-spec write_listing_output_file(Args) -> ok when
    Args :: produce_listing_args().
write_listing_output_file(Args) ->
    #{output_dir := OutputDir} = Args,
    case maps:get(listing_output_file, Args, none) of
        none ->
            ok;
        OutputFile ->
            % The build action depends on this declared file alone, so volatile
            % directory siblings (logs, provider footers) never reach test inputs.
            ResultFile = filename:join(OutputDir, "result"),
            case file:read_file(ResultFile, [raw]) of
                {ok, Contents} ->
                    ok = file:write_file(filename_all_to_filename(OutputFile), Contents, [raw, binary]);
                {error, Reason} ->
                    error({listing_result_missing, ResultFile, Reason})
            end
    end.

-doc """
Runtime listing: stages the required prebuilt artifact.

Normal Buck/TPX discovery always serves `--listing-artifact`; the command
copies its bytes verbatim and never executes suite callbacks. A missing flag
or an unreadable artifact is a loud error, never a silent second listing.
Listing production belongs to the build-only `produce-listing` command (which
calls the producer above), and execution to `run` and the direct one-shot
default handler.
""".
-spec stage_listing(Args) -> ok when
    Args :: list_args().
stage_listing(Args) ->
    #{output_dir := OutputDir} = Args,
    case maps:get(listing_artifact, Args, none) of
        none ->
            error(
                {listing_artifact_required,
                    "list stages the prebuilt artifact from --listing-artifact; produce it "
                    "with the build-only produce-listing command"}
            );
        Artifact ->
            % A missing artifact is a loud error here, never a silent second
            % listing: falling back would hide divergent inputs.
            ArtifactFile = filename_all_to_filename(Artifact),
            case file:read_file(ArtifactFile, [raw]) of
                {ok, Contents} ->
                    ?LOG_DEBUG("Staging prebuilt listing artifact"),
                    ok = file:write_file(filename:join(OutputDir, "result"), Contents, [raw, binary]);
                {error, Reason} ->
                    error({listing_artifact_unreadable, Artifact, Reason})
            end
    end.

-spec running(Args) -> ok when
    Args :: run_args().
running(Args) ->
    #{
        test_info_file := TestInfoFile,
        output_dir := OutputDir,
        tests := Tests,
        start_epmd := StartEpmd,
        edb_code := EdbCode
    } = Args,
    TestInfo0 = test_info:load_from_file(TestInfoFile),
    Listing = run_listing(TestInfo0, Args),
    execute_tests(TestInfo0, OutputDir, Tests, StartEpmd, EdbCode, Listing).

-doc """
Runtime selection: ordered testcase names from the required prebuilt artifact
instead of rediscovering them.

Normal Buck/TPX execution always serves `--listing-artifact`; a missing flag
or an unreadable or malformed artifact is a loud error, never a silent second
listing. Only names are read; the suite beam loads when CT executes.
""".
-spec run_listing(TestInfo, Args) -> [binary()] when
    TestInfo :: #test_info{},
    Args :: run_args() | list_and_run_args().
run_listing(TestInfo, Args) ->
    case maps:get(listing_artifact, Args, none) of
        none ->
            error(
                {listing_artifact_required,
                    "cases are selected from the prebuilt artifact in --listing-artifact; "
                    "produce it with the build-only produce-listing command"}
            );
        Artifact ->
            artifact_listing(TestInfo, Artifact)
    end.

-spec artifact_listing(TestInfo, Artifact) -> [binary()] when
    TestInfo :: #test_info{},
    Artifact :: file:filename_all().
artifact_listing(TestInfo, Artifact) ->
    % Execution applies target-configured modules in this VM (such as providers
    % and the artifact annotation MFA); they resolve via the declared dependencies.
    code:add_paths(TestInfo#test_info.dependencies, cache),
    listing_interfacer:read_json_file(filename_all_to_filename(Artifact)).

-spec execute_tests(TestInfo, OutputDir, Tests, StartEpmd, EdbCode, Listing) -> ok when
    TestInfo :: #test_info{},
    OutputDir :: file:filename_all(),
    Tests :: [string()],
    StartEpmd :: boolean(),
    EdbCode :: string() | none,
    Listing :: [binary()].
execute_tests(TestInfo0, OutputDir, Tests, StartEpmd, EdbCode, Listing) ->
    AbsOutputDir = filename:absname(OutputDir),
    run_parent_providers(TestInfo0, AbsOutputDir),
    ExtraEmuFlags = edb_extra_emu_flags(EdbCode),
    Timeout = max_timeout(TestInfo0, EdbCode),
    StdoutStreaming = stdout_streaming(EdbCode),

    TestInfo1 = TestInfo0#test_info{extra_flags = ExtraEmuFlags ++ TestInfo0#test_info.extra_flags},
    case StartEpmd of
        false -> application:set_env(test_exec, global_epmd_port, global_epmd_port());
        true -> ok
    end,
    test_runner:run_tests(Tests, TestInfo1, AbsOutputDir, Listing, Timeout, StdoutStreaming).

-doc """
Run provider `init/2` and `terminate/1` on the parent VM before launching CT,
without loading the suite BEAM or running listing callbacks.
""".
-spec run_parent_providers(TestInfo, AbsOutputDir) -> ok when
    TestInfo :: #test_info{},
    AbsOutputDir :: file:filename_all().
run_parent_providers(TestInfo, AbsOutputDir) ->
    {ok, ProjectRoot} = file:get_cwd(),
    true = os:putenv("PROJECT_ROOT", ProjectRoot),
    InitProviderState = #init_provider_state{
        output_dir = filename_all_to_filename(AbsOutputDir),
        suite = suite_module(TestInfo#test_info.test_suite),
        raw_target = TestInfo#test_info.raw_target
    },
    Providers = [
        buck_ct_provider:do_init(Provider, InitProviderState)
     || Provider <- TestInfo#test_info.providers
    ],
    lists:foreach(fun buck_ct_provider:do_terminate/1, Providers).

-spec suite_module(file:filename_all()) -> module().
suite_module(SuitePath) ->
    case filename:basename(SuitePath, ".beam") of
        SuiteBin when is_binary(SuiteBin) -> binary_to_atom(SuiteBin);
        SuiteStr when is_list(SuiteStr) -> list_to_atom(SuiteStr)
    end.

-spec get_listing(TestInfo, OutputDir) -> #test_spec_test_case{} when
    TestInfo :: #test_info{},
    OutputDir :: file:filename_all().
get_listing(TestInfo, OutputDir) ->
    code:add_paths(TestInfo#test_info.dependencies, cache),
    Suite = load_suite(TestInfo#test_info.test_suite),

    {ok, ProjectRoot} = file:get_cwd(),
    true = os:putenv("PROJECT_ROOT", ProjectRoot),

    InitProviderState = #init_provider_state{
        output_dir = filename_all_to_filename(OutputDir),
        suite = Suite,
        raw_target = TestInfo#test_info.raw_target
    },
    Providers0 = [
        buck_ct_provider:do_init(Provider, InitProviderState)
     || Provider <- TestInfo#test_info.providers
    ],
    HookModules = get_hooks(TestInfo),
    Providers1 = [buck_ct_provider:do_pre_listing(Provider) || Provider <- Providers0],
    Listing = list_test:list_tests(Suite, HookModules),
    TestNames = [TestCase#test_spec_test_info.name || TestCase <- Listing#test_spec_test_case.testcases],
    {Providers2, FilteredTestNames} = lists:mapfoldl(
        fun buck_ct_provider:do_post_listing/2,
        TestNames,
        Providers1
    ),
    [buck_ct_provider:do_terminate(Provider) || Provider <- Providers2],
    SelectedTestNames = maps:from_keys(FilteredTestNames, true),
    TestCases = [
        TestCase
     || TestCase <- Listing#test_spec_test_case.testcases,
        is_map_key(TestCase#test_spec_test_info.name, SelectedTestNames)
    ],
    Listing#test_spec_test_case{testcases = TestCases}.

%% rudimantary implementation for running tests with buck2 open-sourced test runner

-spec list_and_run(Args, OutputDir) -> boolean() when
    Args :: list_and_run_args(),
    OutputDir :: file:filename().
list_and_run(Args, OutputDir) ->
    #{test_info_file := TestInfoFile, start_epmd := StartEpmd, edb_code := EdbCode} = Args,
    TestInfo = test_info:load_from_file(TestInfoFile),
    % Every supported invocation serves the prebuilt artifact (it is part of
    % the built test command); without one this errors instead of relisting.
    Listing = run_listing(TestInfo, Args),
    Tests = listing_to_testnames(Listing),
    execute_tests(TestInfo, OutputDir, Tests, StartEpmd, EdbCode, Listing),
    ResultsFile = test_result_output:output_file(OutputDir),
    print_results(ResultsFile).

-spec listing_to_testnames([binary()]) -> [string()].
listing_to_testnames(Listing) ->
    [unicode_characters_to_list(Name) || Name <- Listing].

-spec global_epmd_port() -> inet:port_number().
global_epmd_port() ->
    case os:getenv("ERL_EPMD_PORT") of
        false -> 4369;
        Port -> list_to_integer(Port)
    end.

-spec edb_extra_emu_flags(EdbCode) -> [binary()] when
    EdbCode :: string() | none.
edb_extra_emu_flags(none) ->
    [];
edb_extra_emu_flags(EdbCode) ->
    CodeToInject =
        case os:getenv(EdbCode) of
            false -> unicode_characters_to_binary(EdbCode);
            Value -> unicode_characters_to_binary(Value)
        end,
    [~"-eval", CodeToInject].

-spec max_timeout(TestInfo, EdbCode) -> timeout() when
    TestInfo :: #test_info{},
    EdbCode :: string() | none.
max_timeout(_TestInfo, EdbCode) when EdbCode /= none ->
    % We are in a debugging session, so we don't want to ever timeout the suite
    infinity;
max_timeout(TestInfo, _EdbCode = none) ->
    case os:getenv("TPX_TIMEOUT_SEC") of
        false ->
            CtOpts = TestInfo#test_info.ct_opts,
            Multiplier = proplists:get_value(multiply_timetraps, CtOpts, 1),
            %% 9 minutes 30 seconds, giving us 30 seconds to crash multiplied by multiply_timetraps
            round(Multiplier * (9 * 60 + 30) * 1000);
        StrTimeout ->
            InputTimeout = list_to_integer(StrTimeout),
            case InputTimeout of
                _ when InputTimeout > 30 -> (InputTimeout - 30) * 1000;
                _ -> error("Please allow at least 30s for the binary to execute")
            end
    end.

-spec stdout_streaming(EdbCode) -> output_to_stdout | no_output_to_stdout when
    EdbCode :: string() | none.
stdout_streaming(none) -> no_output_to_stdout;
stdout_streaming(_) -> output_to_stdout.

-spec print_results(file:filename()) -> boolean().
print_results(ResultsFile) ->
    {ok, Data} = file:read_file(ResultsFile, [raw]),
    Events = [json:decode(Line) || Line <- binary:split(Data, <<"\n">>, [global, trim_all])],
    {Summary, AnyTestFailure} = lists:foldl(fun print_individual_results/2, {#{}, false}, Events),
    io:format("~n~10s: ~b~n~n", ["TOTAL", lists:sum(maps:values(Summary))]),
    [
        io:format("~10ts: ~b~n", [test_result_output:status_name(Result), Amount])
     || Result := Amount <- Summary
    ],
    AnyTestFailure.

-spec print_individual_results(map(), Acc) -> Acc when Acc :: {#{non_neg_integer() => non_neg_integer()}, boolean()}.
print_individual_results(#{<<"start">> := _}, Acc) ->
    Acc;
print_individual_results(#{<<"run_failure">> := #{<<"details">> := Details}}, {Summary, _}) ->
    print_details(Details),
    {Summary, true};
print_individual_results(
    #{<<"finish">> := #{<<"status">> := Status, <<"message">> := Message}}, {Summary, AnyFailure}
) ->
    NewAnyFailure =
        case test_result_output:status_name(Status) of
            passed ->
                AnyFailure;
            skipped ->
                print_details(Message),
                AnyFailure;
            omitted ->
                AnyFailure;
            _NotPassed ->
                print_details(Message),
                true
        end,
    {Summary#{Status => maps:get(Status, Summary, 0) + 1}, NewAnyFailure}.

-spec print_details(Details) -> ok when
    Details :: unicode:chardata().
print_details(Details) ->
    io:format("~ts~n", [Details]),
    io:format("- - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - -~n"),
    io:format("- - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - -~n").
