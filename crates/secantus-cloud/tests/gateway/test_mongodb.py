"""pymongo through the gateway to a real `secantusd-mdb`."""


def test_create_connect_sleep_and_wake_on_one_client(gateway):
    database = gateway.create("mongodb", name="shop")
    assert gateway.state(database) == "asleep"
    with gateway.mongo(database) as client:
        client.admin.command("ping")
        assert gateway.state(database) == "asleep"
        client.shop.items.insert_one({"_id": 1, "n": 1})
        assert gateway.state(database) == "awake"
        assert gateway.sleep(database).status == 200
        assert gateway.state(database) == "asleep"
        assert client.shop.items.find_one({"_id": 1}) == {"_id": 1, "n": 1}
        assert gateway.state(database) == "awake"
