/* Count source lines from executable AST sites, using innermost window and worker V8 ranges. */
const fs = require("node:fs");
const {execFileSync} = require("node:child_process");
const {parse} = require("acorn");

const [profile, base = "2b6ab9f"] = process.argv.slice(2);
const file = "web/beaver.js";
const source = fs.readFileSync(file, "utf8");
const captures = JSON.parse(fs.readFileSync(profile, "utf8"));
for (const context of ["worker", "window"]) {
    if (!captures.some(script => script.context === context)) throw Error(`missing ${context} coverage`);
}
const contexts = captures.map(script => script.functions.flatMap(fn => fn.ranges));
const sites = new Map();
const ast = parse(source, {ecmaVersion: "latest", sourceType: "module", locations: true});

function visit(node, parent) {
    if (!node?.type) return;
    const type = node.type;
    const operand = parent?.type === "ConditionalExpression" && parent.test !== node ||
        parent?.type === "LogicalExpression" && parent.right === node ||
        parent?.type === "AssignmentPattern" && parent.right === node;
    if ((type.endsWith("Statement") && type !== "BlockStatement" && type !== "EmptyStatement") ||
        type === "VariableDeclaration" || type === "PropertyDefinition" ||
        type === "CallExpression" || type === "NewExpression" || type === "AwaitExpression" ||
        type === "AssignmentExpression" || type === "YieldExpression" || operand ||
        parent?.type === "ArrowFunctionExpression" && parent.body === node && type !== "BlockStatement") {
        const {line, column} = node.loc.start;
        sites.set(node.start, {line, column});
    }
    for (const value of Object.values(node)) {
        if (Array.isArray(value)) value.forEach(child => visit(child, node));
        else if (value?.type) visit(value, node);
    }
}

function covered(offset) {
    return contexts.some(ranges => {
        let inner;
        for (const range of ranges) {
            if (range.startOffset <= offset && offset < range.endOffset &&
                (!inner || range.endOffset - range.startOffset <= inner.endOffset - inner.startOffset)) {
                inner = range;
            }
        }
        return inner?.count > 0;
    });
}

function changedLines() {
    const diff = execFileSync("git", ["diff", "--no-ext-diff", "-U0", base, "--", file], {encoding: "utf8"});
    const lines = new Set();
    for (const [, first, count = "1"] of diff.matchAll(/^@@ .* \+(\d+)(?:,(\d+))? @@/gm)) {
        for (let line = +first; line < +first + +count; line++) lines.add(line);
    }
    return lines;
}

visit(ast);
const changed = changedLines();
for (const [label, include] of [["whole JS facade", () => true], ["changed JS", line => changed.has(line)]]) {
    const all = new Set(), hit = new Set(), missedSites = [];
    for (const [offset, {line, column}] of sites) {
        if (!include(line)) continue;
        all.add(line);
        if (covered(offset)) hit.add(line);
        else missedSites.push([line, column + 1]);
    }
    const siteCount = [...sites.values()].filter(site => include(site.line)).length;
    const missing = [...all].filter(line => !hit.has(line)).sort((a, b) => a - b);
    const partial = missedSites.filter(([line]) => hit.has(line)).map(site => site.join(":"));
    console.log(`${label}: ${hit.size}/${all.size} executable lines (${(100 * hit.size / all.size).toFixed(2)}%)`);
    console.log(`  executable sites: ${siteCount - missedSites.length}/${siteCount}`);
    if (missedSites.length) process.exitCode = 1;
    console.log(`  uncovered lines: ${missing.join(", ") || "none"}`);
    console.log(`  uncovered sites on covered lines: ${partial.join(", ") || "none"}`);
}
