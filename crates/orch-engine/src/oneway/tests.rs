use super::*;
use OneWayKind as K;

fn file(path: &str, old: &str, new: &str) -> Changed {
    let there = |text: &str| (!text.is_empty()).then(|| text.to_owned());
    Changed {
        path: path.to_owned(),
        old: there(old),
        new: there(new),
    }
}

fn kinds(files: &[Changed]) -> Vec<K> {
    classify(files).iter().map(|f| f.kind).collect()
}

fn one(path: &str, old: &str, new: &str) -> Vec<K> {
    kinds(&[file(path, old, new)])
}

const TODOS: &str = "db.execute(\"\"\"\nCREATE TABLE IF NOT EXISTS todos (\n  id INTEGER,\n  title TEXT\n)\n\"\"\")\n";

#[test]
fn a_change_of_a_stored_schema_is_flagged() {
    let add = "ALTER TABLE orders ADD COLUMN due_date DATE;\n";
    for path in [
        "migrations/0004_add_due_date.sql",
        "db/migrate/V4__due_date.sql",
        "prisma/migrations/20250101_due/migration.sql",
        "src/schema.sql",
    ] {
        assert_eq!(one(path, "", add), [K::DbMigration], "{path}");
    }
    let step = "def upgrade():\n    op.add_column('a', c)\n";
    for path in [
        "shop/migrations/0002_auto.py",
        "alembic/versions/ab12_due.py",
    ] {
        assert_eq!(one(path, "", step), [K::DbMigration], "{path}");
    }
    // The program makes its table by itself, so no database that is there gets the column.
    let wider = TODOS.replace("title TEXT", "title TEXT,\n  due DATE");
    assert_eq!(one("app/db.py", TODOS, &wider), [K::DbMigration]);
    assert_eq!(one("app/db.py", TODOS, "pass\n"), [K::DbMigration]);
    let model = "class A(Base):\n    name = Column(String(20))\n";
    assert_eq!(
        one("app/models.py", model, &model.replace("20", "40")),
        [K::DbMigration]
    );
    let prisma = "model A {\n  id Int\n}\n";
    assert_eq!(
        one(
            "prisma/schema.prisma",
            prisma,
            "model A {\n  id String\n}\n"
        ),
        [K::DbMigration]
    );
}

#[test]
fn a_first_schema_and_one_that_only_moves_or_is_laid_out_anew_are_not() {
    assert_eq!(one("app/db.py", "", TODOS), []);
    assert_eq!(one("schema.sql", "", "CREATE TABLE a (id INT);\n"), []);
    let more = format!("{TODOS}db.execute(\"CREATE TABLE tags (id INTEGER)\")\n");
    assert_eq!(one("app/db.py", TODOS, &more), []);
    let flat = "db.execute('create table if not exists todos ( id INTEGER, title TEXT )')\n";
    assert_eq!(one("app/db.py", TODOS, flat), []);
    let moved = [
        file("app/db.py", TODOS, "pass\n"),
        file("app/schema.py", "", TODOS),
    ];
    assert_eq!(kinds(&moved), []);
    let model = "name = Column(String(20))\n";
    let moved = [
        file("app/a.py", model, "pass\n"),
        file("app/b.py", "", "name  = Column(String(20))\n"),
    ];
    assert_eq!(kinds(&moved), []);
    let wider = format!("{model}age = Column(Integer)\n");
    assert_eq!(one("app/models.py", model, &wider), []);
    // Helpers beside the steps, their tests and notes run against no database.
    for path in [
        "src/migrations/runner.py",
        "migrations/__init__.py",
        "migrations/README.md",
        "tests/migrations/0001_x.sql",
        "docs/migrations/0001.md",
    ] {
        assert_eq!(one(path, "a\n", "b = 1\n"), [], "{path}");
    }
}

#[test]
fn sql_that_throws_data_away_is_flagged() {
    for line in [
        "db.execute(\"DROP TABLE todos\")",
        "db.execute(\"DELETE FROM todos\")",
        "db.execute(\"UPDATE todos SET done = 0\")",
        "db.execute(\"TRUNCATE todos\")",
    ] {
        assert_eq!(
            one("app/db.py", "x = 1\n", &format!("x = 1\n{line}\n")),
            [K::DestructiveData],
            "{line}"
        );
    }
    let drop = "alter table a drop column b;\n";
    assert_eq!(
        one("migrations/0005_drop.sql", "", drop),
        [K::DbMigration, K::DestructiveData]
    );
}

#[test]
fn deleting_one_row_and_the_way_back_of_a_migration_are_not() {
    for line in [
        "db.execute(\"DELETE FROM todos WHERE id = ?\", (i,))",
        "db.execute(\"DELETE FROM todos \" \"WHERE id = ?\", (i,))",
        "db.execute(\"\"\"UPDATE todos\nSET done = 1\nWHERE id = ?\"\"\", (i,))",
        "db.execute(\"INSERT INTO a VALUES (1) ON CONFLICT (id) DO UPDATE SET n = 1\")",
        "shutil.rmtree(build_dir)",
        "# DROP TABLE is never used here",
        "print('delete from the list')",
    ] {
        assert_eq!(one("app/db.py", "", &format!("{line}\n")), [], "{line}");
    }
    let goose = "CREATE TABLE a (id INT);\n-- +goose Down\nDROP TABLE a;\n";
    assert_eq!(one("migrations/0001_a.sql", "", goose), [K::DbMigration]);
    let down = "DROP TABLE a;\n";
    assert_eq!(
        one("migrations/000001_a.down.sql", "", down),
        [K::DbMigration]
    );
    let alembic =
        "def upgrade():\n    pass\n\ndef downgrade():\n    op.execute(\"DROP TABLE a\")\n";
    assert_eq!(
        one("alembic/versions/ab12_a.py", "", alembic),
        [K::DbMigration]
    );
    let rust = "fn a() {}\n\n#[cfg(test)]\nmod tests {\n    fn b() {\n        c(\"DELETE FROM a\");\n    }\n}\n";
    assert_eq!(one("src/a.rs", "", rust), []);
    assert_eq!(one("src/a/tests.rs", "", "c(\"DELETE FROM a\");\n"), []);
    // It was there before.
    let old = "db.execute(\"DELETE FROM todos\")\n";
    assert_eq!(one("app/db.py", old, &format!("{old}x = 1\n")), []);
}

#[test]
fn a_public_name_that_goes_is_flagged() {
    for (path, old, new) in [
        (
            "api/routes.py",
            "@app.get(\"/orders\")\n",
            "@app.get(\"/order-list\")\n",
        ),
        ("api/routes.py", "@bp.route('/orders')\n", "pass\n"),
        (
            "shop/urls.py",
            "path('orders/', v),\n",
            "path('sales/', v),\n",
        ),
        (
            "src/app.ts",
            "app.get('/orders', f)\n",
            "app.post('/orders', f)\n",
        ),
        ("main.go", "mux.HandleFunc(\"/orders\", f)\n", "x := 1\n"),
        ("src/web.rs", ".route(\"/orders\", get(f))\n", "fn a() {}\n"),
        (
            "app/cli.py",
            "p.add_argument(\n    '-o', '--out', help='where')\n",
            "p.add_argument('-o', '--output', help='where')\n",
        ),
        ("app/cli.py", "sub.add_parser(\"export\")\n", "pass\n"),
        (
            "src/main.rs",
            "#[arg(long = \"out\")]\n",
            "#[arg(long = \"output\")]\n",
        ),
        (
            "src/shop/__init__.py",
            "from .cart import (\n    add,\n    total,\n)\n",
            "from .cart import add\n",
        ),
        (
            "shop/cart.py",
            "__all__ = ['add', 'total']\n",
            "__all__ = ['add']\n",
        ),
        (
            "src/index.ts",
            "export { add, sum as total } from './a'\n",
            "export { add } from './a'\n",
        ),
        (
            "crates/shop/src/lib.rs",
            "pub fn total() {}\n",
            "fn total() {}\n",
        ),
        (
            "api/shop.proto",
            "string name = 1;\nstring note = 2;\n",
            "string name = 1;\n",
        ),
        (
            "openapi.yaml",
            "paths:\n  /orders:\n    get: x\n",
            "paths:\n  /sales:\n    get: x\n",
        ),
        (
            "schema.graphql",
            "type A {\n  id: ID\n  name: String\n}\n",
            "type A {\n  id: ID\n}\n",
        ),
    ] {
        assert_eq!(one(path, old, new), [K::PublicApi], "{path}: {new}");
    }
}

const ROUTER: &str = "router = APIRouter(prefix=\"/orders\")\n@router.get(\"/\")\n";

#[test]
fn the_front_part_of_an_address_that_goes_is_flagged() {
    for (path, old, new) in [
        ("api/orders.py", ROUTER, ROUTER.replace("/orders", "/sales")),
        (
            "api/main.py",
            "app.include_router(orders.router, tags=[\"a\"], prefix=\"/orders\")\n",
            "app.include_router(orders.router, tags=[\"a\"])\n".into(),
        ),
        (
            "api/__main__.py",
            "app.register_blueprint(orders, url_prefix='/orders')\n",
            "app.register_blueprint(orders, url_prefix='/sales')\n".into(),
        ),
        (
            "shop/urls.py",
            "router.register(r'orders', OrderViewSet)\n",
            "router.register(r'sales', OrderViewSet)\n".into(),
        ),
        (
            "src/app.ts",
            "app.use('/api/orders', orders)\n",
            "app.use('/api/sales', orders)\n".into(),
        ),
        (
            "src/app.ts",
            "app.register(import('./orders'), { prefix: '/orders' })\n",
            "app.register(import('./orders'), { prefix: '/sales' })\n".into(),
        ),
        (
            "main.go",
            "r.Group(\"/orders\")\n",
            "r.Group(\"/sales\")\n".into(),
        ),
        (
            "src/web.rs",
            ".nest(\"/orders\", orders())\n",
            ".nest(\"/sales\", orders())\n".into(),
        ),
    ] {
        assert_eq!(one(path, old, &new), [K::PublicApi], "{path}: {new}");
    }
    let get = "export async function GET() {}\nexport const POST = f\n";
    let page = "export default function handler(req, res) {}\n";
    for (from, to, text) in [
        ("app/api/orders/route.ts", "app/api/sales/route.ts", get),
        (
            "web/src/app/api/[id]/route.js",
            "web/src/app/api/[id]/x/route.js",
            get,
        ),
        ("pages/api/orders.ts", "pages/api/sales.ts", page),
        (
            "src/pages/api/orders/index.ts",
            "src/pages/api/sales/index.ts",
            page,
        ),
    ] {
        let moved = [file(from, text, ""), file(to, "", text)];
        let flags = classify(&moved);
        assert_eq!(flags.len(), 1, "{from}");
        assert_eq!(
            (flags[0].kind, &flags[0].paths[..]),
            (K::PublicApi, &[from.to_owned()][..])
        );
    }
    // One verb of a file that stays.
    let left = "export async function GET() {}\n";
    assert_eq!(one("app/api/orders/route.ts", get, left), [K::PublicApi]);
}

#[test]
fn an_address_put_together_another_way_is_not_flagged() {
    let whole = "@app.get(\"/orders\")\n@app.get(\"/orders/{id}\")\n";
    let parts =
        "router = APIRouter(prefix=\"/orders\")\n@router.get(\"\")\n@router.get(\"/{order}\")\n";
    for (old, new) in [(whole, parts), (parts, whole)] {
        let moved = [file("api/main.py", old, ""), file("api/orders.py", "", new)];
        assert_eq!(kinds(&moved), [], "{new}");
    }
    // The front part is said where the router is used, not where it is made.
    let moved = [
        file(
            "api/orders.py",
            ROUTER,
            "router = APIRouter()\n@router.get(\"/\")\n",
        ),
        file(
            "api/main.py",
            "",
            "app.include_router(orders, prefix=\"/orders\")\n",
        ),
    ];
    assert_eq!(kinds(&moved), []);
    let get = "export async function GET() {}\n";
    let page = "export default function Page() {}\n";
    for (from, to, text) in [
        // A folder in brackets is no part of the address, nor is the name of a parameter.
        (
            "app/api/orders/[id]/route.ts",
            "app/(shop)/api/orders/[orderId]/route.ts",
            get,
        ),
        ("pages/api/orders.ts", "app/api/orders/route.ts", get),
        ("app/orders/page.tsx", "app/sales/page.tsx", page),
        ("src/pages/Orders.tsx", "src/pages/Sales.tsx", page),
        // A helper that lies beside the addresses.
        (
            "src/pages/api/client.ts",
            "src/api/client.ts",
            "export const get = f\n",
        ),
        ("src/orders/route.ts", "src/sales/route.ts", get),
    ] {
        let moved = [file(from, text, ""), file(to, "", text)];
        assert_eq!(kinds(&moved), [], "{from}");
    }
    let more = "app.use('/api', api)\n";
    assert_eq!(
        one("src/app.ts", more, &format!("{more}app.use('/b', b)\n")),
        []
    );
    assert_eq!(
        one("src/app.ts", "app.use(cors())\n", "app.use(helmet())\n"),
        []
    );
}

const ARGS: &str = "#[derive(Parser)]
struct Args {
    /// Where the result goes.
    #[arg(short, long, value_parser = [\"a\", \"b\"])]
    out_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Subcommand)]
enum Command {
    /// Every note.
    ShowAll {
        #[arg(long)]
        // Newest first.
        newest: bool,
    },
    #[command(name = \"rm\")]
    Remove(Remove),
}
";

#[test]
fn an_option_or_a_subcommand_that_clap_names_after_the_code_is_flagged_when_it_goes() {
    for (from, to) in [
        ("out_dir", "output"),
        ("newest", "latest"),
        ("ShowAll", "List"),
        ("\"rm\"", "\"remove\""),
        ("short, long", "short"),
    ] {
        let new = ARGS.replace(from, to);
        assert_eq!(one("src/main.rs", ARGS, &new), [K::PublicApi], "{from}");
    }
}

#[test]
fn an_option_that_keeps_its_name_and_one_that_never_had_a_name_are_not() {
    for (from, to) in [
        // Said by hand now, or kept beside the new name.
        ("long, value", "long = \"out-dir\", value"),
        (
            "long, value_parser = [\"a\", \"b\"])]\n    out_dir",
            "long, alias = \"out-dir\")]\n    output",
        ),
        ("Remove(Remove)", "Delete(Remove)"),
        ("command: Command", "todo: Command"),
        ("ShowAll {", "Export,\n    ShowAll {"),
        (
            "#[arg(long)]\n        // Newest first.\n        newest: bool",
            "#[arg(long)]\n        newest: bool,\n        #[arg(long)]\n        all: bool",
        ),
    ] {
        assert!(ARGS.contains(from), "{from}");
        assert_eq!(
            one("src/main.rs", ARGS, &ARGS.replace(from, to)),
            [],
            "{to}"
        );
    }
    let place = "#[arg(help = \"what\")]\nfile: PathBuf,\n";
    assert_eq!(
        one("src/main.rs", place, &place.replace("file", "path")),
        []
    );
    let inner = "#[derive(Debug)]\nenum State {\n    Open,\n}\n";
    assert_eq!(
        one("src/main.rs", inner, &inner.replace("Open", "Shut")),
        []
    );
}

#[test]
fn a_public_name_that_comes_or_moves_and_a_private_one_that_goes_are_not() {
    for (path, old, new) in [
        (
            "api/routes.py",
            "@app.get(\"/a\")\n",
            "@app.get(\"/a\")\n@app.get(\"/b\")\n",
        ),
        // The same address for whoever calls it.
        (
            "api/routes.py",
            "@app.get(\"/a/{id}\")\n",
            "@app.get(\"/a/{todo_id}/\")\n",
        ),
        (
            "api/routes.py",
            "@app.get(\"/a\")\n",
            "@app.route(\"/a\")\n",
        ),
        (
            "src/client.ts",
            "api.get('/orders')\n",
            "api.get('/sales')\n",
        ),
        (
            "app/cli.py",
            "add_argument('--a')\n",
            "add_argument('--a')\nadd_argument('--b')\n",
        ),
        // No package lists it, so only this project calls it.
        (
            "app/cart.py",
            "def total():\n    pass\n",
            "def add():\n    pass\n",
        ),
        ("src/cart.rs", "pub fn total() {}\n", "pub fn add() {}\n"),
        (
            "src/ui/index.ts",
            "export { A } from './a'\n",
            "export { B } from './b'\n",
        ),
        (
            "src/shop/__init__.py",
            "from pathlib import Path\nfrom .a import b\n",
            "from .a import b\n",
        ),
        ("tests/test_api.py", "@app.get(\"/a\")\n", "pass\n"),
        ("docs/api.md", "app.get('/a')\n", "gone\n"),
    ] {
        assert_eq!(one(path, old, new), [], "{path}: {new}");
    }
    let moved = [
        file("api/a.py", "@app.get(\"/a\")\nadd_argument('--x')\n", ""),
        file("api/b.py", "", "@app.get(\"/a\")\nadd_argument('--x')\n"),
    ];
    assert_eq!(kinds(&moved), []);
}

#[test]
fn a_renamed_stored_field_names_both_ends() {
    let store = |key: &str| format!("json.dump({{\"{key}\": title}}, f)\n");
    for (path, old, new, from, to) in [
        (
            "app/store.py",
            store("title"),
            store("name"),
            "title",
            "name",
        ),
        (
            "app/store.py",
            "SCHEMA_VERSION = 1\n".into(),
            "SCHEMA_VERSION = 2\n".into(),
            "SCHEMA_VERSION = 1",
            "SCHEMA_VERSION = 2",
        ),
        (
            "src/a.rs",
            "#[serde(rename = \"due\")]\n".into(),
            "#[serde(rename = \"deadline\")]\n".into(),
            "due",
            "deadline",
        ),
        (
            "a.go",
            "Due string `json:\"due,omitempty\"`\n".into(),
            "Due string `json:\"deadline\"`\n".into(),
            "due",
            "deadline",
        ),
    ] {
        let flags = classify(&[file(path, &old, &new)]);
        assert_eq!(flags.len(), 1, "{path}");
        assert_eq!(flags[0].kind, K::DataFormat);
        let named = |end: &str| flags[0].why.text_args[end].clone();
        assert_eq!(
            named("field_from"),
            DisplayText::new(from, TextOrigin::Worker)
        );
        assert_eq!(named("field_to").text, to);
        assert_eq!(flags[0].undo.args["cards"], Scalar::Int(1));
    }
    for (path, old, new) in [
        (
            "app/store.py",
            store("title"),
            format!("{}\"due\": d\n", store("title")),
        ),
        // Nothing here is written to a file.
        (
            "app/view.py",
            "x = {\"title\": 1}\n".into(),
            "x = {\"name\": 1}\n".into(),
        ),
        ("app/a.py", "VERSION = 1\n".into(), "VERSION = 2\n".into()),
    ] {
        assert_eq!(one(path, &old, &new), [], "{path}");
    }
}

#[test]
fn who_may_do_what_is_flagged_once_somebody_relies_on_it() {
    let old = "def allowed(user):\n    return user.admin\n";
    let new = "def allowed(user):\n    return True\n";
    for path in ["app/auth.py", "src/permissions.ts", "src/oauth/token.go"] {
        assert_eq!(one(path, old, new), [K::AuthPermission], "{path}");
        assert_eq!(one(path, "", new), [], "{path} is new");
        let told = format!("# who may come in\n\n{old}");
        assert_eq!(one(path, old, &told), [], "a comment in {path}");
    }
    for path in [
        "app/authors.py",
        "src/AuthLayout.tsx",
        "src/auth.css",
        "tests/test_auth.py",
        ".env.example",
    ] {
        assert_eq!(one(path, old, new), [], "{path}");
    }
}

#[test]
fn packages_licenses_and_releases() {
    for (path, old, new, kind) in [
        (
            "Gemfile",
            "gem \"rails\", \"~> 7.1\"\n",
            "gem \"rails\", \"~> 8.0\"\n",
            K::DependencyMajor,
        ),
        (
            "composer.json",
            "{}",
            "{\"require\": {\"a/b\": \"^2.0\"}}",
            K::DependencyMajor,
        ),
        ("LICENSE", "MIT License\n", "Apache License\n", K::License),
        ("LICENSE", "", "MIT License\n", K::License),
        (
            "pyproject.toml",
            "license = \"MIT\"\n",
            "license = \"GPL-3.0\"\n",
            K::License,
        ),
        (
            ".github/workflows/release.yml",
            "on: tag\n",
            "on: push\n",
            K::CiRelease,
        ),
    ] {
        assert_eq!(one(path, old, new), [kind], "{path}");
    }
    for (path, old, new) in [
        (
            "Gemfile",
            "gem \"rails\", \"~> 7.1\"\n",
            "gem \"rails\", \"~> 7.2\"\n",
        ),
        (
            "LICENSE",
            "MIT License\n(c) 2025 A\n",
            "MIT License\n(c) 2025-2026 A\n",
        ),
        ("app/license.py", "a = 1\n", "a = 2\n"),
        (
            "package.json",
            "{\"license\": \"MIT\"}\n",
            "{\"license\": \"MIT\", \"x\": 1}\n",
        ),
        (".github/ISSUE_TEMPLATE/bug.md", "a\n", "b\n"),
        (".pre-commit-config.yaml", "a: 1\n", "a: 2\n"),
    ] {
        assert_eq!(one(path, old, new), [], "{path}");
    }
}

#[test]
fn ordinary_work_is_not_flagged_and_an_unread_file_counts_by_its_path() {
    for (path, old, new) in [
        (
            "src/todo.py",
            "def add(t):\n    pass\n",
            "def add(t, due=None):\n    pass\n",
        ),
        ("src/App.tsx", "<p>a</p>\n", "<p>b</p>\n"),
        ("README.md", "a\n", "DROP TABLE a\n"),
        ("config/settings.json", "{\"a\": 1}\n", "{\"b\": 1}\n"),
        (
            "Makefile",
            "clean:\n\trm -rf dist\n",
            "clean:\n\trm -rf dist build\n",
        ),
    ] {
        assert_eq!(one(path, old, new), [], "{path}");
    }
    let unread = |path: &str| Changed {
        path: path.to_owned(),
        old: Some(String::new()),
        new: Some(String::new()),
    };
    assert_eq!(kinds(&[unread("app/db.py")]), []);
    assert_eq!(
        kinds(&[unread("migrations/0001_data.sql")]),
        [K::DbMigration]
    );
}

#[test]
fn a_plan_is_flagged_by_the_paths_it_names() {
    let card = |kind, owns: &[&str]| {
        let mut spec = CardSpec::new("a", kind, "a", "a");
        spec.owns_paths = owns.iter().map(|p| (*p).to_owned()).collect();
        spec
    };
    let there = ["src/auth.py".to_owned(), "src/app.py".to_owned()];
    let found = |specs: &[CardSpec]| {
        let flags = of_plan(specs, &there)?;
        Some(
            flags
                .into_iter()
                .map(|f| (f.kind, f.paths))
                .collect::<Vec<_>>(),
        )
    };
    let build = CardKind::Build;
    assert_eq!(
        found(&[
            card(build, &["src/auth.py", "src/app.py"]),
            card(build, &["db/migrations/**"]),
        ]),
        Some(vec![
            (K::DbMigration, vec!["db/migrations/**".to_owned()]),
            (K::AuthPermission, vec!["src/auth.py".to_owned()]),
        ])
    );
    // A folder that also holds the file, a file still to be written, and the tests.
    for spec in [
        card(build, &["src/**"]),
        card(build, &["src/oauth.py"]),
        card(CardKind::Test, &["tests/migrations/**"]),
    ] {
        assert_eq!(found(&[spec]), None);
    }
}

#[test]
fn a_change_of_many_files_says_how_many_it_does_not_name() {
    let step = "def upgrade():\n    op.add_column('a', c)\n";
    let steps = |n: usize| -> Vec<Changed> {
        (0..n)
            .map(|i| file(&format!("alembic/versions/{i:02}.py"), "", step))
            .collect()
    };
    for (n, named, left_out) in [(20, 20, None), (23, 20, Some(3))] {
        let flags = classify(&steps(n));
        assert_eq!(flags.len(), 1);
        assert_eq!(
            (flags[0].paths.len(), flags[0].paths_left_out),
            (named, left_out)
        );
    }
}
