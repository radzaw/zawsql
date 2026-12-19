using System.Text.Json;
using ZawSQL.Tests.Infrastructure;

namespace ZawSQL.Tests.Integration;

[Collection(DbCollection.Name)]
public class BrowseTests(TestDatabase t)
{
    static string?[] Row(JsonElement rows, int i) => rows[i].EnumerateArray().Select(v => v.ValueKind == JsonValueKind.Null ? null : v.GetString()).ToArray();

    [DbFact]
    public async Task Lists_databases_and_all_object_types()
    {
        var dbs = (await t.App.GetAsync($"/s/{t.Sid}/databases")).Expect().EnumerateArray().Select(x => x.GetString()).ToList();
        Assert.Contains(t.Db, dbs);

        var objs = (await t.App.GetAsync($"/s/{t.Sid}/objects?db={t.Db}")).Expect().EnumerateArray()
            .Select(o => $"{o.GetProperty("type").GetString()}:{o.GetProperty("name").GetString()}").ToList();
        Assert.Contains("table:customers", objs);
        Assert.Contains("view:v_orders", objs);
        Assert.Contains("procedure:top_customers", objs);
        Assert.Contains("function:sneaky", objs);
        Assert.Contains("trigger:trg_orders_bi", objs);
    }

    [DbFact]
    public async Task Routines_come_with_their_parameters_for_editor_hints()
    {
        var list = (await t.App.GetAsync($"/s/{t.Sid}/routines?db={t.Db}")).Expect().EnumerateArray().ToList();
        var proc = list.Single(r => r.GetProperty("name").GetString() == "top_customers");
        Assert.Equal("procedure", proc.GetProperty("type").GetString());
        Assert.Equal(JsonValueKind.Null, proc.GetProperty("returns").ValueKind);
        var p = Assert.Single(proc.GetProperty("params").EnumerateArray());
        Assert.Equal("IN", p.GetProperty("mode").GetString());
        Assert.Equal("n", p.GetProperty("name").GetString());
        Assert.Matches(@"^int(\(\d+\))?$", p.GetProperty("type").GetString()!.ToLowerInvariant()); // MariaDB: int(11)

        // A function without parameters: only its return type, no parameter row.
        var fn = list.Single(r => r.GetProperty("name").GetString() == "sneaky");
        Assert.Equal("function", fn.GetProperty("type").GetString());
        Assert.StartsWith("int", fn.GetProperty("returns").GetString()!.ToLowerInvariant());
        Assert.Empty(fn.GetProperty("params").EnumerateArray());
    }

    [DbFact]
    public async Task Table_metadata_includes_columns_indexes_foreign_keys_and_create_code()
    {
        var c = (await t.App.GetAsync($"/s/{t.Sid}/table?db={t.Db}&table=customers")).Expect();
        Assert.Equal(10, c.GetProperty("columns").GetArrayLength());
        var idx = c.GetProperty("indexes").EnumerateArray().ToDictionary(i => i.GetProperty("name").GetString()!, i => i.GetProperty("type").GetString());
        Assert.Equal("PRIMARY", idx["PRIMARY"]);
        Assert.Equal("UNIQUE", idx["uq_email"]);
        Assert.Equal("KEY", idx["idx_name"]);
        Assert.Contains("CREATE TABLE", c.GetProperty("create").GetString());
        Assert.Equal("Customer list", c.GetProperty("options").GetProperty("comment").GetString());

        var o = (await t.App.GetAsync($"/s/{t.Sid}/table?db={t.Db}&table=orders")).Expect();
        var fk = Assert.Single(o.GetProperty("foreignKeys").EnumerateArray());
        Assert.Equal("customers", fk.GetProperty("refTable").GetString());
        Assert.Equal("CASCADE", fk.GetProperty("onDelete").GetString());
    }

    [DbFact]
    public async Task Relations_list_a_tables_foreign_keys_and_those_pointing_at_it()
    {
        var res = await t.App.GetAsync($"/s/{t.Sid}/relations?db={t.Db}&table=orders");
        Assert.Empty(res.Log); // asked on every Data tab open: not logged
        var o = res.Expect();
        var fk = Assert.Single(o.GetProperty("outgoing").EnumerateArray());
        Assert.Equal("customers", fk.GetProperty("refTable").GetString());
        Assert.Equal(t.Db, fk.GetProperty("refDb").GetString());
        Assert.Equal(["customer_id"], fk.GetProperty("columns").EnumerateArray().Select(x => x.GetString()));
        Assert.Equal(["id"], fk.GetProperty("refColumns").EnumerateArray().Select(x => x.GetString()));
        Assert.Empty(o.GetProperty("incoming").EnumerateArray());

        var c = (await t.App.GetAsync($"/s/{t.Sid}/relations?db={t.Db}&table=customers")).Expect();
        Assert.Empty(c.GetProperty("outgoing").EnumerateArray());
        var inc = Assert.Single(c.GetProperty("incoming").EnumerateArray());
        Assert.Equal("orders", inc.GetProperty("table").GetString());
        Assert.Equal(t.Db, inc.GetProperty("db").GetString());
        Assert.Equal(["customer_id"], inc.GetProperty("columns").EnumerateArray().Select(x => x.GetString()));
        Assert.Equal(["id"], inc.GetProperty("refColumns").EnumerateArray().Select(x => x.GetString()));
    }

    [DbFact]
    public async Task Test_data_info_has_columns_keys_and_parent_samples()
    {
        var res = await t.App.GetAsync($"/s/{t.Sid}/datagen?db={t.Db}&table=orders");
        Assert.Empty(res.Log);
        var o = res.Expect();
        Assert.Contains(o.GetProperty("columns").EnumerateArray(), c => c.GetProperty("name").GetString() == "customer_id");
        Assert.True(o.GetProperty("columns").EnumerateArray().First().GetProperty("isAutoIncrement").GetBoolean());
        var sample = Assert.Single(o.GetProperty("samples").EnumerateArray());
        Assert.Equal("fk_orders_customer", sample.GetProperty("name").GetString());
        Assert.True(sample.GetProperty("rows").GetArrayLength() >= 2);
        Assert.Equal("int", sample.GetProperty("kinds")[0].GetString());
        // orders.id is AUTO_INCREMENT: no maximum needed.
        Assert.Empty(o.GetProperty("maxima").EnumerateObject());

        // sales has a composite primary key with a non-AUTO_INCREMENT integer: its current maximum comes along.
        var s = (await t.App.GetAsync($"/s/{t.Sid}/datagen?db={t.Db}&table=sales")).Expect();
        Assert.True(s.GetProperty("maxima").TryGetProperty("id", out _));
    }

    [DbFact]
    public async Task Claude_explain_checks_its_request_before_starting_claude()
    {
        var empty = await t.App.PostAsync($"/s/{t.Sid}/claude/explain", new { kind = "error", sql = " ", database = t.Db });
        Assert.False(empty.Ok);
        Assert.Contains("no statement", empty.Error);
        var kind = await t.App.PostAsync($"/s/{t.Sid}/claude/explain", new { kind = "poem", sql = "SELECT 1", database = t.Db });
        Assert.False(kind.Ok);
        Assert.Contains("Unknown kind", kind.Error);
        var model = await t.App.PostAsync($"/s/{t.Sid}/claude/explain", new { kind = "error", sql = "SELECT 1", error = "x", database = t.Db, model = "bad model; rm -rf" });
        Assert.False(model.Ok);
        Assert.Contains("model name", model.Error);
    }

    [DbFact]
    public async Task Data_values_are_formatted_for_display()
    {
        var d = (await t.App.GetAsync($"/s/{t.Sid}/data?db={t.Db}&table=customers&limit=1000&order=id")).Expect();
        var alice = Row(d.GetProperty("rows"), 0);
        Assert.Equal("120.50", alice[3]);
        Assert.Equal("0xDEADBEEF", alice[5]);
        Assert.Equal("1", alice[6]);
        Assert.Equal("1990-05-01", alice[8]);
        Assert.Equal("line1\nline2", alice[9]);
        Assert.Matches(@"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d", alice[7]);
        Assert.Null(Row(d.GetProperty("rows"), 1)[2]);
        Assert.Equal("Zoë Ünicode", Row(d.GetProperty("rows"), 2)[1]);
        Assert.Equal("primary", d.GetProperty("keySource").GetString());

        var orders = (await t.App.GetAsync($"/s/{t.Sid}/data?db={t.Db}&table=orders&order=total&dir=desc")).Expect().GetProperty("rows");
        Assert.Equal("1E+20", Row(orders, 0)[2]);
        Assert.Contains(orders.EnumerateArray(), r => r[3].GetString() == "-01:00:00");
    }

    [DbFact]
    public async Task Where_filter_paging_and_tables_without_key()
    {
        var f = (await t.App.GetAsync($"/s/{t.Sid}/data?db={t.Db}&table=customers&where={Uri.EscapeDataString("name LIKE 'Z%'")}")).Expect();
        Assert.Equal(1, f.GetProperty("rows").GetArrayLength());

        // Page within the three seeded rows only; other tests may add customers to the shared schema.
        var page = (await t.App.GetAsync($"/s/{t.Sid}/data?db={t.Db}&table=customers&limit=2&offset=2&order=id&where={Uri.EscapeDataString("id <= 3")}")).Expect();
        Assert.Equal(1, page.GetProperty("rows").GetArrayLength());
        Assert.Equal("3", page.GetProperty("rows")[0][0].GetString());

        var logs = (await t.App.GetAsync($"/s/{t.Sid}/data?db={t.Db}&table=logs")).Expect();
        Assert.Equal("none", logs.GetProperty("keySource").GetString());

        var v = (await t.App.GetAsync($"/s/{t.Sid}/data?db={t.Db}&table=v_orders")).Expect();
        Assert.True(v.GetProperty("isView").GetBoolean());
    }

    [DbFact]
    public async Task Hidden_columns_are_left_out_of_the_select()
    {
        string Hide(params string[] names) => Uri.EscapeDataString(System.Text.Json.JsonSerializer.Serialize(names));
        // The key stays (edits find rows by it); every table column is still described, `fetched` says which the rows hold.
        var d = (await t.App.GetAsync($"/s/{t.Sid}/data?db={t.Db}&table=customers&order=id&limit=1&hide={Hide("id", "AVATAR", "notes", "nope")}")).Expect();
        var fetched = d.GetProperty("fetched").EnumerateArray().Select(x => x.GetString()).ToList();
        Assert.Contains("id", fetched);
        Assert.DoesNotContain("avatar", fetched);
        Assert.DoesNotContain("notes", fetched);
        Assert.Contains("name", fetched);
        Assert.Equal(fetched.Count, d.GetProperty("rows")[0].GetArrayLength());
        var cols = d.GetProperty("columns").EnumerateArray().ToList();
        Assert.Contains(cols, c => c.GetProperty("name").GetString() == "avatar" && c.GetProperty("kind").GetString() == "binary");
        Assert.Equal("Alice", d.GetProperty("rows")[0][fetched.IndexOf("name")].GetString());

        // Without a unique key every column is read (edits match on all of them); nothing hidden: SELECT * as before.
        var logs = (await t.App.GetAsync($"/s/{t.Sid}/data?db={t.Db}&table=logs&hide={Hide("msg")}")).Expect();
        Assert.Equal(System.Text.Json.JsonValueKind.Null, logs.GetProperty("fetched").ValueKind);
        Assert.Equal(3, logs.GetProperty("rows")[0].GetArrayLength());
        var all = (await t.App.GetAsync($"/s/{t.Sid}/data?db={t.Db}&table=customers&limit=1")).Expect();
        Assert.Equal(System.Text.Json.JsonValueKind.Null, all.GetProperty("fetched").ValueKind);

        var bad = await t.App.GetAsync($"/s/{t.Sid}/data?db={t.Db}&table=customers&hide=notjson");
        Assert.False(bad.Ok);
    }

    [DbFact]
    public async Task Partitions_are_reported()
    {
        var p = (await t.App.GetAsync($"/s/{t.Sid}/table?db={t.Db}&table=sales")).Expect().GetProperty("partitions");
        Assert.Equal("RANGE", p.GetProperty("method").GetString());
        var parts = p.GetProperty("partitions").EnumerateArray().ToList();
        Assert.Equal(["p2023", "pmax"], parts.Select(x => x.GetProperty("name").GetString()));
        Assert.Equal("MAXVALUE", parts[1].GetProperty("description").GetString());
        Assert.Equal("old", parts[0].GetProperty("comment").GetString());

        var none = (await t.App.GetAsync($"/s/{t.Sid}/table?db={t.Db}&table=customers")).Expect().GetProperty("partitions");
        Assert.Equal(JsonValueKind.Null, none.ValueKind);
    }

    [DbFact]
    public async Task Subpartitions_are_reported_with_names_and_comments()
    {
        var auto = "sub_auto_" + t.Suffix;
        var named = "sub_named_" + t.Suffix;
        await t.ExecRootAsync($"""
            CREATE TABLE `{auto}` (id INT NOT NULL, y INT NOT NULL, PRIMARY KEY (id, y))
            PARTITION BY RANGE (y) SUBPARTITION BY HASH (id) SUBPARTITIONS 2 (
              PARTITION p0 VALUES LESS THAN (2000) COMMENT 'old', PARTITION p1 VALUES LESS THAN MAXVALUE)
            """);
        await t.ExecRootAsync($"""
            CREATE TABLE `{named}` (id INT NOT NULL, y INT NOT NULL, PRIMARY KEY (id, y))
            PARTITION BY LIST (y) SUBPARTITION BY KEY (id) (
              PARTITION p0 VALUES IN (1, 2) COMMENT 'pc' (SUBPARTITION s0 COMMENT 'sc0', SUBPARTITION s1),
              PARTITION p1 VALUES IN (3) (SUBPARTITION s2, SUBPARTITION s3))
            """);

        var a = (await t.App.GetAsync($"/s/{t.Sid}/table?db={t.Db}&table={auto}")).Expect().GetProperty("partitions");
        Assert.Equal("HASH", a.GetProperty("subMethod").GetString());
        Assert.Equal("`id`", a.GetProperty("subExpression").GetString());
        var ap = a.GetProperty("partitions").EnumerateArray().ToList();
        // The server names them <partition>sp<n>; a subpartition without a comment shows the partition's.
        Assert.Equal(["p0sp0", "p0sp1"], ap[0].GetProperty("subNames").EnumerateArray().Select(x => x.GetString()));
        Assert.Equal(["old", "old"], ap[0].GetProperty("subComments").EnumerateArray().Select(x => x.GetString()));
        Assert.Equal(2, ap[1].GetProperty("subpartitions").GetInt32());

        var n = (await t.App.GetAsync($"/s/{t.Sid}/table?db={t.Db}&table={named}")).Expect().GetProperty("partitions");
        Assert.Equal("KEY", n.GetProperty("subMethod").GetString());
        var np = n.GetProperty("partitions").EnumerateArray().ToList();
        Assert.Equal(["s0", "s1"], np[0].GetProperty("subNames").EnumerateArray().Select(x => x.GetString()));
        Assert.Equal(["sc0", "pc"], np[0].GetProperty("subComments").EnumerateArray().Select(x => x.GetString()));
        Assert.Equal(["s2", "s3"], np[1].GetProperty("subNames").EnumerateArray().Select(x => x.GetString()));
        // Plain partitions have no subpartitions.
        var plain = (await t.App.GetAsync($"/s/{t.Sid}/table?db={t.Db}&table=sales")).Expect().GetProperty("partitions");
        Assert.Empty(plain.GetProperty("partitions")[0].GetProperty("subNames").EnumerateArray());
    }

    [DbFact]
    public async Task Show_create_and_host_information()
    {
        var code = (await t.App.GetAsync($"/s/{t.Sid}/create?db={t.Db}&type=procedure&name=top_customers")).Expect().GetProperty("code").GetString();
        Assert.Contains("top_customers", code);

        foreach (var kind in new[] { "databases", "variables", "status", "processes", "collations", "engines" })
        {
            var rs = (await t.App.GetAsync($"/s/{t.Sid}/host?kind={kind}")).Expect();
            Assert.True(rs.GetProperty("rows").GetArrayLength() > 0, kind);
        }
    }
}
