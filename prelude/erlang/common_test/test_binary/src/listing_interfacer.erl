%% Copyright (c) Meta Platforms, Inc. and affiliates.
%%
%% This source code is licensed under both the MIT license found in the
%% LICENSE-MIT file in the root directory of this source tree and the Apache
%% License, Version 2.0 found in the LICENSE-APACHE file in the root directory
%% of this source tree.

%% @format
-module(listing_interfacer).

-compile(warn_missing_spec_all).

-export([produce_json_file/3]).

-include_lib("common/include/tpx_records.hrl").

-import(common_util, [unicode_characters_to_binary/1]).

-spec produce_json_file(OutputDir, TestCase, SuiteSourcePath) -> ok when
    OutputDir :: file:filename_all(),
    TestCase :: #test_spec_test_case{},
    SuiteSourcePath :: binary() | undefined.
produce_json_file(OutputDir, TestCase, SuiteSourcePath) ->
    Filename = filename:join(OutputDir, ~"result"),
    {ok, Fd} = file:open(Filename, [write, raw, binary]),
    try
        lists:foreach(
            fun(TestInfo) ->
                TestInfoJson = test_info_to_json_line(TestInfo, SuiteSourcePath),
                ok = file:write(Fd, [TestInfoJson, ~"\n"])
            end,
            TestCase#test_spec_test_case.testcases
        )
    after
        file:close(Fd)
    end.

-spec test_info_to_json_line(TestInfo, SuiteSourcePath) -> iodata() when
    TestInfo :: #test_spec_test_info{},
    SuiteSourcePath :: binary() | undefined.
test_info_to_json_line(TestInfo, SuiteSourcePath) ->
    {M, F, A} = TestInfo#test_spec_test_info.breakpoint,
    BreakpointFun = unicode_characters_to_binary(io_lib:format(~"~s:~s/~p", [M, F, A])),
    Entry = #{
        testcase => TestInfo#test_spec_test_info.name,
        filter => TestInfo#test_spec_test_info.filter,
        breakpoint => #{type => function, functionName => BreakpointFun}
    },
    % NB. json:encode() guarantees the output is in one line
    case SuiteSourcePath of
        undefined -> json:encode(Entry);
        _ -> json:encode(Entry#{filename => SuiteSourcePath})
    end.
