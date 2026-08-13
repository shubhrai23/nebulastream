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

#include <Functions/ConditionalLogicalFunction.hpp>

#include <iterator>
#include <optional>
#include <ranges>
#include <span>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <DataTypes/DataType.hpp>
#include <DataTypes/DataTypeProvider.hpp>
#include <Functions/LogicalFunction.hpp>
#include <Schema/Field.hpp>
#include <Schema/Schema.hpp>
#include <Schema/SchemaFwd.hpp>
#include <Serialization/LogicalFunctionReflection.hpp>
#include <Util/PlanRenderer.hpp>
#include <Util/Reflection.hpp>
#include <fmt/format.h>
#include <fmt/ranges.h>
#include <ErrorHandling.hpp>
#include <LogicalFunctionRegistry.hpp>

namespace NES
{
namespace
{
/// A single WHEN condition together with its THEN result.
struct WhenThen
{
    LogicalFunction condition;
    LogicalFunction result;
};

/// Groups the leading (condition, result) elements of the flat child list into pairs. The caller
/// passes the child list without its trailing default, so the span always holds an even number of
/// elements.
std::vector<WhenThen> groupWhenThenPairs(std::span<const LogicalFunction> whenThenChildren)
{
    std::vector<WhenThen> whenThens;
    whenThens.reserve(whenThenChildren.size() / 2);
    for (auto condition = whenThenChildren.begin(); condition != whenThenChildren.end(); condition += 2)
    {
        whenThens.push_back(WhenThen{.condition = *condition, .result = *std::next(condition)});
    }
    return whenThens;
}
}

ConditionalLogicalFunction::ConditionalLogicalFunction(std::vector<LogicalFunction> children)
    : dataType(DataTypeProvider::provideDataType(DataType::Type::UNDEFINED)), children(std::move(children))
{
    INVARIANT(
        this->children.size() >= 3 and this->children.size() % 2 == 1,
        "ConditionalLogicalFunction requires an odd number of children >= 3 (when/then pairs plus a default), but got {}",
        this->children.size());
    dataType = this->children.back().getDataType();
}

DataType ConditionalLogicalFunction::getDataType() const
{
    return dataType;
}

std::vector<LogicalFunction> ConditionalLogicalFunction::getChildren() const
{
    return children;
}

ConditionalLogicalFunction ConditionalLogicalFunction::withChildren(const std::vector<LogicalFunction>& children) const
{
    return ConditionalLogicalFunction{children};
}

std::string_view ConditionalLogicalFunction::getType() const
{
    return NAME;
}

bool ConditionalLogicalFunction::operator==(const ConditionalLogicalFunction& rhs) const
{
    return children == rhs.children;
}

std::string ConditionalLogicalFunction::explain(ExplainVerbosity verbosity) const
{
    /// Rendered in function-call form because the SQL parser does not support the CASE WHEN syntax yet.
    const auto explained = children | std::views::transform([verbosity](const LogicalFunction& child) { return child.explain(verbosity); })
        | std::ranges::to<std::vector>();
    return fmt::format("{}({})", NAME, fmt::join(explained, ", "));
}

LogicalFunction ConditionalLogicalFunction::withInferredDataType(const Schema<Field, Unordered>& schema) const
{
    auto inferredChildren = children
        | std::views::transform([&schema](const LogicalFunction& child) { return child.withInferredDataType(schema); })
        | std::ranges::to<std::vector>();

    /// The trailing element is the default result; its type is the type of the whole expression.
    const auto& resultType = inferredChildren.back().getDataType();
    const auto whenThens = groupWhenThenPairs(std::span{inferredChildren}.first(inferredChildren.size() - 1));

    for (const auto& [condition, result] : whenThens)
    {
        if (not condition.getDataType().isType(DataType::Type::BOOLEAN))
        {
            throw DifferentFieldTypeExpected("CASE WHEN condition must be BOOLEAN, but got {}", condition.getDataType());
        }
        if (result.getDataType() != resultType)
        {
            throw DifferentFieldTypeExpected(
                "CASE WHEN results must all share the default result's type {}, but got {}", resultType, result.getDataType());
        }
    }

    return withChildren(inferredChildren);
}

Reflected
Reflector<ConditionalLogicalFunction>::operator()(const ConditionalLogicalFunction& function, const ReflectionContext& context) const
{
    detail::ReflectedConditionalLogicalFunction reflected;
    reflected.children = function.children | std::views::transform([](const LogicalFunction& child) { return std::make_optional(child); })
        | std::ranges::to<std::vector>();
    return context.reflect(reflected);
}

ConditionalLogicalFunction
Unreflector<ConditionalLogicalFunction>::operator()(const Reflected& reflected, const ReflectionContext& context) const
{
    auto [childrenOpts] = context.unreflect<detail::ReflectedConditionalLogicalFunction>(reflected);
    std::vector<LogicalFunction> children;
    children.reserve(childrenOpts.size());
    for (const auto& childOpt : childrenOpts)
    {
        if (not childOpt.has_value())
        {
            throw CannotDeserialize("ConditionalLogicalFunction child is missing");
        }
        children.push_back(childOpt.value());
    }
    if (children.size() < 3 or children.size() % 2 == 0)
    {
        throw CannotDeserialize("ConditionalLogicalFunction requires an odd number of children >= 3, but got {}", children.size());
    }
    return ConditionalLogicalFunction{std::move(children)};
}

LogicalFunctionRegistryReturnType
LogicalFunctionGeneratedRegistrar::RegisterConditionalLogicalFunction(LogicalFunctionRegistryArguments arguments)
{
    /// The argument count comes straight from the user's query, so a bad count is reported rather than asserted.
    if (arguments.children.size() < 3 or arguments.children.size() % 2 == 0)
    {
        throw CannotDeserialize(
            "Conditional requires an odd number of arguments >= 3 (condition/result pairs plus a default), but got {}",
            arguments.children.size());
    }
    return ConditionalLogicalFunction{std::move(arguments.children)};
}
}
