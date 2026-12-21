from settings import MEMBER_DISCOUNT


def final_price(price, member):
    if member:
        return round(price * (1 - MEMBER_DISCOUNT), 2)
    return price
