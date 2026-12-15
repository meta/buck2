%% Copyright (c) Meta Platforms, Inc. and affiliates.
%%
%% This source code is licensed under both the MIT license found in the
%% LICENSE-MIT file in the root directory of this source tree and the Apache
%% License, Version 2.0 found in the LICENSE-APACHE file in the root directory
%% of this source tree.

%% @format
-module(listing_interfacer).

-compile(warn_missing_spec_all).

-export([produce_json_file/3, produce_json_file/4, read_json_file/1]).

-include_lib("common/include/tpx_records.hrl").

-import(common_util, [unicode_characters_to_binary/1]).

-spec produce_json_file(OutputDir, TestCase, SuiteSourcePath) -> ok when
    OutputDir :: file:filename_all(),
    TestCase :: #test_spec_test_case{},
    SuiteSourcePath :: binary() | undefined.
produce_json_file(OutputDir, TestCase, SuiteSourcePath) ->
    produce_json_file(OutputDir, TestCase, SuiteSourcePath, #{}).

-doc """
Listing entry point with start lines. Callers without source metadata use
`produce_json_file/3` and keep filename-only output.
""".
-spec produce_json_file(OutputDir, TestCase, SuiteSourcePath, StartLines) -> ok when
    OutputDir :: file:filename_all(),
    TestCase :: #test_spec_test_case{},
    SuiteSourcePath :: binary() | undefined,
    StartLines :: #{mfa() => non_neg_integer()}.
produce_json_file(OutputDir, TestCase, SuiteSourcePath, StartLines) ->
    Filename = filename:join(OutputDir, ~"result"),
    {ok, Fd} = file:open(Filename, [write, raw, binary]),
    try
        lists:foreach(
            fun(TestInfo) ->
                TestInfoJson = test_info_to_json_line(TestInfo, SuiteSourcePath, StartLines),
                ok = file:write(Fd, [TestInfoJson, ~"\n"])
            end,
            TestCase#test_spec_test_case.testcases
        )
    after
        file:close(Fd)
    end.

-spec test_info_to_json_line(TestInfo, SuiteSourcePath, StartLines) -> iodata() when
    TestInfo :: #test_spec_test_info{},
    SuiteSourcePath :: binary() | undefined,
    StartLines :: #{mfa() => non_neg_integer()}.
test_info_to_json_line(TestInfo, SuiteSourcePath, StartLines) ->
    {M, F, A} = TestInfo#test_spec_test_info.breakpoint,
    BreakpointFun = unicode_characters_to_binary(io_lib:format(~"~s:~s/~p", [M, F, A])),
    Entry = #{
        testcase => TestInfo#test_spec_test_info.name,
        filter => TestInfo#test_spec_test_info.filter,
        breakpoint => #{type => function, functionName => BreakpointFun}
    },
    % NB. json:encode() guarantees the output is in one line
    case SuiteSourcePath of
        undefined ->
            json:encode(Entry);
        _ ->
            Entry1 = Entry#{filename => SuiteSourcePath},
            json:encode(add_start_line(Entry1, maps:get({M, F, A}, StartLines, undefined)))
    end.

-spec add_start_line(Entry, StartLine) -> map() when
    Entry :: map(),
    StartLine :: non_neg_integer() | undefined.
add_start_line(Entry, Start) when is_integer(Start), Start >= 0 ->
    Entry#{start_line => Start};
add_start_line(Entry, _) ->
    Entry.

-doc """
Reads the ordered testcase names from Buck's build-time listing.

An unreadable file or any malformed line is a loud error, never a silent
rediscovery; extra keys are ignored.
""".
-spec read_json_file(File) -> [binary()] when
    File :: file:filename_all().
read_json_file(File) ->
    case file:read_file(File, [raw]) of
        {ok, Contents} ->
            [
                line_to_testcase_name(File, Line)
             || Line <- binary:split(Contents, ~"\n", [global, trim_all])
            ];
        {error, Reason} ->
            error({listing_artifact_unreadable, File, Reason})
    end.

-doc """
Decodes one line to its testcase name; anything else is malformed.
""".
-spec line_to_testcase_name(File, Line) -> binary() when
    File :: file:filename_all(),
    Line :: binary().
line_to_testcase_name(File, Line) ->
    try json:decode(Line) of
        #{<<"testcase">> := TestCase} when is_binary(TestCase) ->
            TestCase;
        _ ->
            error({listing_artifact_malformed, File})
    catch
        _:_ ->
            error({listing_artifact_malformed, File})
    end.
