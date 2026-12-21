import type { ESTree } from "@oxlint/plugins";
import { defineRule } from "@oxlint/plugins";
import { MESSAGE_IDS, RULE_NAMES } from "../../contract.ts";
import type { NamedIdentifier } from "./shared.ts";
import {
	getPropertyName,
	testInsideExternalDeclaration,
	unwrapExpression,
	withoutLeadingUnderscores,
} from "./shared.ts";

export const RULE_NAME = RULE_NAMES.noCommonBooleanFunctionPrefixes;

const MSG_ID =
	MESSAGE_IDS.noCommonBooleanFunctionPrefixes.reservedBooleanPrefix;
const BOOLEAN_VALUE_PREFIX = /^(?:is|are|has|should)[^a-z]/;

type ObjectExpressionProperty = Extract<
	ESTree.ObjectExpression["properties"][number],
	{ readonly type: "Property" }
>;

function testForFunctionValue(node: ESTree.Expression | null): boolean {
	const expression = node === null ? null : unwrapExpression(node);
	return (
		expression?.type === "ArrowFunctionExpression" ||
		expression?.type === "FunctionExpression" ||
		expression?.type === "TSEmptyBodyFunctionExpression"
	);
}

export const rule = defineRule({
	meta: {
		type: "suggestion",
		docs: {
			description:
				"Reserve `is`, `are`, `has`, and `should` prefixes followed by a non-lowercase ASCII character for boolean values rather than functions.",
		},
		schema: [],
		messages: {
			[MSG_ID]:
				"Function `{{name}}` uses a prefix reserved for boolean values. Functions are themselves truthy, so omitting `()` would silently behave as true. Use a verb prefix such as `check`, `test`, or `verify` instead.",
		},
	},
	create(ctx) {
		function checkName(node: NamedIdentifier) {
			if (
				BOOLEAN_VALUE_PREFIX.test(
					withoutLeadingUnderscores(node.name),
				) &&
				!testInsideExternalDeclaration(node)
			) {
				ctx.report({
					node,
					messageId: MSG_ID,
					data: { name: node.name },
				});
			}
		}

		function checkPropertyName(key: ESTree.PropertyKey, computed: boolean) {
			const name = getPropertyName(key, computed);
			if (name) {
				checkName(name);
			}
		}

		function checkFunction(node: ESTree.Function) {
			if (node.id) {
				checkName(node.id);
			}
			checkParameters(node.params);
		}

		function checkMethod(node: ESTree.MethodDefinition) {
			if (node.kind === "method" && !node.override) {
				checkPropertyName(node.key, node.computed);
			}
		}

		function checkProperty(
			node: ESTree.PropertyDefinition | ESTree.AccessorProperty,
		) {
			if (node.override) {
				return;
			}
			if (
				testForFunctionValue(node.value) ||
				testForFunctionType(node.typeAnnotation?.typeAnnotation)
			) {
				checkPropertyName(node.key, node.computed);
			}
		}

		function testForFunctionType(type: ESTree.TSType | undefined): boolean {
			if (!type) {
				return false;
			}

			switch (type.type) {
				case "TSFunctionType":
				case "TSConstructorType":
					return true;
				case "TSParenthesizedType":
					return testForFunctionType(type.typeAnnotation);
				case "TSIntersectionType":
				case "TSUnionType":
					return type.types.some(testForFunctionType);
				default:
					return false;
			}
		}

		function checkBinding(node: ESTree.Node) {
			switch (node.type) {
				case "Identifier":
					if (
						testForFunctionType(node.typeAnnotation?.typeAnnotation)
					) {
						checkName(node);
					}
					break;
				case "AssignmentPattern":
					if (
						node.left.type === "Identifier" &&
						(testForFunctionValue(node.right) ||
							testForFunctionType(
								node.left.typeAnnotation?.typeAnnotation,
							))
					) {
						checkName(node.left);
					} else {
						checkBinding(node.left);
					}
					break;
				case "ArrayPattern":
					for (const element of node.elements) {
						if (element) {
							checkBinding(element);
						}
					}
					break;
				case "ObjectPattern":
					for (const property of node.properties) {
						checkBinding(
							property.type === "RestElement"
								? property.argument
								: property.value,
						);
					}
					break;
				case "RestElement":
					checkBinding(node.argument);
					break;
				case "TSParameterProperty":
					checkBinding(node.parameter);
					break;
				default:
					break;
			}
		}

		function checkParameters(nodes: Array<ESTree.ParamPattern>) {
			for (const node of nodes) {
				checkBinding(node);
			}
		}

		function checkObjectProperty(node: ObjectExpressionProperty) {
			if (
				node.kind === "init" &&
				(node.method || testForFunctionValue(node.value))
			) {
				checkPropertyName(node.key, node.computed);
			}
		}

		return {
			FunctionDeclaration: checkFunction,
			FunctionExpression: checkFunction,
			TSDeclareFunction: checkFunction,
			TSEmptyBodyFunctionExpression: checkFunction,
			ArrowFunctionExpression(node) {
				checkParameters(node.params);
			},
			TSFunctionType(node) {
				checkParameters(node.params);
			},
			TSConstructorType(node) {
				checkParameters(node.params);
			},
			TSCallSignatureDeclaration(node) {
				checkParameters(node.params);
			},
			TSConstructSignatureDeclaration(node) {
				checkParameters(node.params);
			},
			TSIndexSignature(node) {
				checkParameters(node.parameters);
			},
			CatchClause(node) {
				if (node.param) {
					checkBinding(node.param);
				}
			},
			VariableDeclarator(node) {
				if (
					node.id.type === "Identifier" &&
					(testForFunctionValue(node.init) ||
						testForFunctionType(
							node.id.typeAnnotation?.typeAnnotation,
						))
				) {
					checkName(node.id);
				} else {
					checkBinding(node.id);
				}
			},
			ObjectExpression(node) {
				for (const property of node.properties) {
					if (property.type === "Property") {
						checkObjectProperty(property);
					}
				}
			},
			MethodDefinition: checkMethod,
			TSAbstractMethodDefinition: checkMethod,
			PropertyDefinition: checkProperty,
			TSAbstractPropertyDefinition: checkProperty,
			AccessorProperty: checkProperty,
			TSAbstractAccessorProperty: checkProperty,
			TSMethodSignature(node) {
				if (node.kind === "method") {
					checkPropertyName(node.key, node.computed);
				}
				checkParameters(node.params);
			},
			TSPropertySignature(node) {
				if (testForFunctionType(node.typeAnnotation?.typeAnnotation)) {
					checkPropertyName(node.key, node.computed);
				}
			},
		};
	},
});
