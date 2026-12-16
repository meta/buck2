%% Copyright (c) Meta Platforms, Inc. and affiliates.
%%
%% This source code is licensed under both the MIT license found in the
%% LICENSE-MIT file in the root directory of this source tree and the Apache
%% License, Version 2.0 found in the LICENSE-APACHE file in the root directory
%% of this source tree.

%% @format
-module(listing_provider).

-export([init/2, pre_listing/1, post_listing/2, pre_running/1, terminate/1]).
-export_type([args/0]).

-include_lib("common/include/buck_ct_records.hrl").

-type options() :: #{
    expected := buck_ct_provider:test_names(),
    filtered := buck_ct_provider:test_names(),
    output_file := string(),
    forbid_listing => boolean(),
    record_lifecycle => boolean()
}.
-type args() :: [options()].
-type state() :: #{
    options := options(),
    output_dir := file:filename(),
    suite := module(),
    suite_loaded := boolean(),
    project_root := string() | false,
    raw_target := binary(),
    phase := parent | child
}.
-type failure_state() ::
    error | crash | unexpected | invalid_list | invalid_test_name | unknown_test_name.

-spec init(Args, InitState) -> {ok, state()} when
    Args :: args(),
    InitState :: #init_provider_state{}.
init(Args, InitState) ->
    [Options] = Args,
    Suite = InitState#init_provider_state.suite,
    {ok, #{
        options => Options,
        output_dir => InitState#init_provider_state.output_dir,
        suite => Suite,
        suite_loaded => code:is_loaded(Suite) =/= false,
        project_root => os:getenv("PROJECT_ROOT"),
        raw_target => InitState#init_provider_state.raw_target,
        phase => parent
    }}.

-spec pre_listing(State) -> {ok, state() | updated} | unexpected when
    State :: state() | update | unexpected.
pre_listing(update) ->
    {ok, updated};
pre_listing(unexpected) ->
    unexpected;
pre_listing(#{options := #{forbid_listing := true}}) ->
    error(unexpected_pre_listing);
pre_listing(State) ->
    {ok, State}.

-spec post_listing(TestNames, State) ->
    {ok, [binary() | invalid_test_name] | invalid_list, state() | failure_state()}
    | {error, test_error}
    | unexpected
when
    TestNames :: buck_ct_provider:test_names(),
    State :: state() | failure_state().
post_listing(_TestNames, error) ->
    {error, test_error};
post_listing(_TestNames, crash) ->
    error(test_crash);
post_listing(_TestNames, unexpected) ->
    unexpected;
post_listing(_TestNames, invalid_list) ->
    {ok, invalid_list, invalid_list};
post_listing(_TestNames, invalid_test_name) ->
    {ok, [invalid_test_name], invalid_test_name};
post_listing(_TestNames, unknown_test_name) ->
    {ok, [~".missing"], unknown_test_name};
post_listing(_TestNames, #{options := #{forbid_listing := true}}) ->
    error(unexpected_post_listing);
post_listing(TestNames, State) when is_map(State) ->
    #{options := Options} = State,
    #{expected := TestNames, filtered := FilteredTestNames} = Options,
    {ok, apply_env_filter(FilteredTestNames), State#{options => Options#{expected => FilteredTestNames}}}.

-spec pre_running(State) -> {ok, state()} when State :: state().
pre_running(State) ->
    {ok, State#{phase => child}}.

% Test-only sensitivity for the runtime-env contract test: when it sets
% CT_BUILD_LISTING_TEST_VAR, drop the last case so the test can tell
% influence apart from independence. Unset elsewhere, a no-op.
-spec apply_env_filter(buck_ct_provider:test_names()) -> buck_ct_provider:test_names().
apply_env_filter(TestNames) ->
    case {os:getenv("CT_BUILD_LISTING_TEST_VAR"), TestNames} of
        {false, _} -> TestNames;
        {_, []} -> [];
        {_, [_ | _]} -> lists:droplast(TestNames)
    end.

-spec terminate(State) -> {ok, state()} when State :: state().
terminate(State) ->
    #{options := Options, output_dir := OutputDir} = State,
    #{output_file := OutputFile} = Options,
    FilePath = filename:join(OutputDir, OutputFile),
    case maps:get(record_lifecycle, Options, false) of
        true ->
            Entry = #{
                phase => maps:get(phase, State),
                pid => os:getpid(),
                output_dir => OutputDir,
                suite => maps:get(suite, State),
                suite_loaded => maps:get(suite_loaded, State),
                project_root => maps:get(project_root, State),
                raw_target => maps:get(raw_target, State)
            },
            Line = common_util:unicode_characters_to_binary(io_lib:format("~tp.~n", [Entry])),
            ok = file:write_file(FilePath, Line, [append, raw, binary]);
        false ->
            #{expected := TestNames} = Options,
            ok = file:write_file(FilePath, term_to_binary(TestNames))
    end,
    {ok, State}.
