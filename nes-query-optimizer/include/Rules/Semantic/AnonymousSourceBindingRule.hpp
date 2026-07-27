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

#pragma once
#include <memory>
#include <string_view>

#include <Operators/LogicalOperator.hpp>
#include <Plans/LogicalPlan.hpp>
#include <Rules/Rule.hpp>
#include <Catalog.hpp>

namespace NES
{

/// The AnonymousSourceBindingPhase replaces all anonymously defined sources with physical sources based on the given source configuration.

class AnonymousSourceBindingRule
{
public:
    explicit AnonymousSourceBindingRule(const std::shared_ptr<Catalog>& catalog) : catalog{catalog} { }

    static constexpr std::string_view NAME = "AnonymousSourceBindingRule";

    [[nodiscard]] LogicalPlan apply(const LogicalPlan& queryPlan) const;

private:
    [[nodiscard]] LogicalOperator bindAnonymousSourceLogicalOperators(const LogicalOperator& current) const;
    const std::shared_ptr<Catalog> catalog;
};

static_assert(RuleConcept<AnonymousSourceBindingRule, LogicalPlan>);
}
