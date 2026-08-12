/*
    Licensed under the Apache License, Version 2.0 (the "License");
    you may not use this file except in compliance with the License.
    You may obtain a copy of the License at

        https://www.apache.org/licenses/LICENSE-2.0

    Unless required by applicable law or agreed to in writing, software
    distributed under the License is distributed on an "AS IS" BASIS,
    WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
    See the License for the specific language governing permissions and
    limitations under the License.
*/

#include <cstdint>
#include <string>
#include <string_view>
#include <vector>

#include <Util/Logger/LogLevel.hpp>
#include <Util/Logger/Logger.hpp>
#include <Util/Logger/impl/NesLogger.hpp>
/// NOLINTNEXTLINE(misc-header-include-cycle): the generated bridge header and the planner header include each other, and both are guarded.
#include <coordinator/lib.h>
#include <gtest/gtest.h>
#include <rust/cxx.h>
#include <BaseUnitTest.hpp>
#include <ErrorHandling.hpp>

namespace NES
{
/// Covers the statement surface that answers with data instead of with a rendered string: the id of a
/// created query, a typed status read, and a wait on one query. Every case here is settled by the
/// catalog alone, so the coordinator runs without an engine behind it and the suite stays in the fast
/// tier. What a query does once it is deployed is covered where a worker actually runs.
class EmbeddedCoordinatorTest : public Testing::BaseUnitTest
{
public:
    static void SetUpTestSuite()
    {
        Logger::setupLogging("EmbeddedCoordinator.log", LogLevel::LOG_DEBUG);
        NES_INFO("Setup EmbeddedCoordinator class.");
    }

    static void TearDownTestSuite() { NES_INFO("Tear down EmbeddedCoordinator class."); }

    /// An empty database path selects the throwaway in-memory catalog. Remote mode keeps the
    /// in-process worker out of it: nothing here waits for a query to run, and starting an engine
    /// would cost a buffer pool per test.
    static rust::Box<EmbeddedCoordinator> startCoordinator()
    {
        return start_embedded_coordinator(rust::Str{}, WorkerMode::Remote, rust::Str{});
    }

    /// Remote mode substitutes no host, so every statement names the worker it belongs to.
    static std::vector<std::string_view> setupStatements()
    {
        return {
            R"(CREATE WORKER 'localhost:8080' SET ('localhost:9090' AS DATA, 10 AS "CAPACITY"))",
            "CREATE LOGICAL SOURCE mock_source (a UINT64 NOT NULL, b UINT64 NOT NULL)",
            R"(CREATE PHYSICAL SOURCE FOR mock_source TYPE File
               SET ('localhost:8080' AS "SOURCE"."HOST", 'does_not_exist' AS "SOURCE".FILE_PATH, 'CSV' AS INPUT_FORMATTER."TYPE"))",
            R"(CREATE SINK mock_sink (a UINT64 NOT NULL, b UINT64 NOT NULL) TYPE VOID SET ('localhost:8080' AS "SINK"."HOST"))"};
    }

    static rust::Str str(const std::string_view text) { return rust::Str{text.data(), text.size()}; }
};

/// The typed submit reports success as a zero code and hands back the id of the query it created, which
/// is what lets a caller address one query afterwards. Everything that creates no query reports a zero
/// id, so a caller can submit its setup statements through the same call and still tell them apart.
TEST_F(EmbeddedCoordinatorTest, TypedSubmitReturnsQueryIdForQueryAndZeroForDdl)
{
    const auto coordinator = startCoordinator();

    for (const auto& statement : setupStatements())
    {
        const auto submitted = coordinator->submit(str(statement));
        EXPECT_EQ(submitted.error.code, 0) << std::string{submitted.error.msg};
        EXPECT_EQ(submitted.query_id, 0);
    }

    const auto submitted = coordinator->submit(str(R"(SELECT * FROM mock_source INTO mock_sink SET ('phase1:1' AS "QUERY"."NAME"))"));
    ASSERT_EQ(submitted.error.code, 0) << std::string{submitted.error.msg};
    EXPECT_NE(submitted.query_id, 0);

    const auto byId = coordinator->status(submitted.query_id);
    EXPECT_EQ(byId.error.code, 0);
    ASSERT_TRUE(byId.found);
    EXPECT_EQ(byId.id, submitted.query_id);

    /// The name is stored SQL case-folded, so a caller correlating on it has to fold too.
    const auto byName = coordinator->status_by_name(str("PHASE1:1"));
    EXPECT_EQ(byName.error.code, 0);
    ASSERT_TRUE(byName.found);
    EXPECT_EQ(byName.id, submitted.query_id);
}

/// The reason the typed submit exists. A rejected statement used to arrive as an exception carrying a
/// message, which dropped the code the planner had already determined; here it has to survive as data.
TEST_F(EmbeddedCoordinatorTest, BindFailureCarriesErrorCode)
{
    const auto coordinator = startCoordinator();

    const auto submitted = coordinator->submit(str("DROP WORKER"));
    EXPECT_EQ(submitted.error.code, static_cast<uint16_t>(ErrorCode::InvalidQuerySyntax));
    EXPECT_FALSE(std::string{submitted.error.msg}.empty());
    EXPECT_EQ(submitted.query_id, 0);
}

/// Waiting on a query nobody created must not park forever. Reporting it as a read that found nothing
/// keeps the failure distinguishable from a query that ran and stopped.
TEST_F(EmbeddedCoordinatorTest, AwaitUnknownQueryReturnsNotFound)
{
    const auto coordinator = startCoordinator();

    const auto awaited = coordinator->await_query(999999);
    EXPECT_EQ(awaited.error.code, 0) << std::string{awaited.error.msg};
    EXPECT_FALSE(awaited.found);
}
}
